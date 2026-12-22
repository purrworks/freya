//! Host-owned local package installation and uninstallation store.
//!
//! A [`PackageStore`] manages one existing, real package root directory (for
//! example `plugins/`) and installs validated local Freya package directories
//! without executing package code or opening a network connection. Installation
//! validates the manifest, confined entry, symlink-free tree, strict entries
//! (`app.toml` at the package root and `.lua` sources only), UTF-8 Lua 5.4
//! syntax and bounded file, directory, byte, path and depth limits, copies the
//! tree into a hidden staging directory inside the store root, revalidates the
//! staged copy and commits it with a same-filesystem rename.
//!
//! New packages are installed at `<root>/<package-id>`. Duplicate package ids
//! are rejected unless the caller selects [`PackageReplacePolicy::AllowNewerVersion`],
//! which compares versions under a documented deterministic ordering and
//! preserves the previous package directory until the staged replacement is
//! atomically committed (restoring it when the commit rename fails). Failed
//! operations remove their hidden staging and backup directories, and
//! [`PackageStore::uninstall`] revalidates a discovered package directory under
//! the canonical root before renaming it to a hidden trash directory and
//! deleting only that directory.
//!
//! The store is a host-only Rust API: no Lua SDK function, manifest field,
//! capability request or UI node exposes a store path, installation token or
//! uninstallation authority. Mutations and catalog reads for one canonical
//! root are serialized by a per-root mutex without holding any runtime lock, so
//! unrelated package roots and runtime work continue independently. The store
//! never runs a Lua realm, grants a capability or starts an app instance.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use freya_lua_host::validate_lua_source;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{PackageId, PackageKind, PackageManifest, PackageVersion};

use super::discovery::{canonical_package_root, discover_packages, PACKAGE_MANIFEST_FILE};
use super::luarocks::{map_luarocks_tree, LuaRocksError, LuaRocksRequest, LuaRocksRunner};

const INSTALL_STAGING_PREFIX: &str = ".freya-install-staging";
const INSTALL_BACKUP_PREFIX: &str = ".freya-install-backup";
const INSTALL_TRASH_PREFIX: &str = ".freya-install-trash";
const LUAROCKS_STAGING_PREFIX: &str = ".freya-luarocks-staging";
const HIDDEN_PATH_ATTEMPTS: usize = 32;

static NEXT_HIDDEN_PATH: AtomicU64 = AtomicU64::new(1);
static ROOT_LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

/// Bounds enforced when validating a local or LuaRocks package source tree.
///
/// The limits apply to the complete package tree below the package root,
/// including `app.toml` and every Lua module. File counts count regular files,
/// directory counts count subdirectories below the package root, byte limits
/// use raw file sizes and `max_depth` limits the number of nested
/// subdirectories below the package root (`0` allows root files only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackageInstallLimits {
    max_files: usize,
    max_directories: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
    max_depth: usize,
    max_path_bytes: usize,
}

impl PackageInstallLimits {
    /// Default maximum regular file count per package tree.
    pub const DEFAULT_MAX_FILES: usize = 256;
    /// Default maximum subdirectory count per package tree.
    pub const DEFAULT_MAX_DIRECTORIES: usize = 64;
    /// Default maximum byte size of one package file.
    pub const DEFAULT_MAX_FILE_BYTES: u64 = 1024 * 1024;
    /// Default maximum total byte size of a package tree.
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
    /// Default maximum nested subdirectory depth below the package root.
    pub const DEFAULT_MAX_DEPTH: usize = 16;
    /// Default maximum byte length of one `/`-separated relative package path.
    pub const DEFAULT_MAX_PATH_BYTES: usize = 512;

    /// Sets the maximum regular file count per package tree.
    pub const fn with_max_files(mut self, max_files: usize) -> Self {
        self.max_files = max_files;
        self
    }

    /// Sets the maximum subdirectory count per package tree.
    pub const fn with_max_directories(mut self, max_directories: usize) -> Self {
        self.max_directories = max_directories;
        self
    }

    /// Sets the maximum byte size of one package file.
    pub const fn with_max_file_bytes(mut self, max_file_bytes: u64) -> Self {
        self.max_file_bytes = max_file_bytes;
        self
    }

    /// Sets the maximum total byte size of a package tree.
    pub const fn with_max_total_bytes(mut self, max_total_bytes: u64) -> Self {
        self.max_total_bytes = max_total_bytes;
        self
    }

    /// Sets the maximum nested subdirectory depth below the package root.
    pub const fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Sets the maximum byte length of one relative package path.
    pub const fn with_max_path_bytes(mut self, max_path_bytes: usize) -> Self {
        self.max_path_bytes = max_path_bytes;
        self
    }

    /// Returns the maximum regular file count per package tree.
    pub const fn max_files(&self) -> usize {
        self.max_files
    }

    /// Returns the maximum subdirectory count per package tree.
    pub const fn max_directories(&self) -> usize {
        self.max_directories
    }

    /// Returns the maximum byte size of one package file.
    pub const fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes
    }

    /// Returns the maximum total byte size of a package tree.
    pub const fn max_total_bytes(&self) -> u64 {
        self.max_total_bytes
    }

    /// Returns the maximum nested subdirectory depth below the package root.
    pub const fn max_depth(&self) -> usize {
        self.max_depth
    }

    /// Returns the maximum byte length of one relative package path.
    pub const fn max_path_bytes(&self) -> usize {
        self.max_path_bytes
    }
}

impl Default for PackageInstallLimits {
    fn default() -> Self {
        Self {
            max_files: Self::DEFAULT_MAX_FILES,
            max_directories: Self::DEFAULT_MAX_DIRECTORIES,
            max_file_bytes: Self::DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: Self::DEFAULT_MAX_TOTAL_BYTES,
            max_depth: Self::DEFAULT_MAX_DEPTH,
            max_path_bytes: Self::DEFAULT_MAX_PATH_BYTES,
        }
    }
}

/// Policy for an installation whose package id is already present in the store
/// root.
///
/// [`PackageReplacePolicy::RejectExisting`] is the default and reports
/// [`RuntimeErrorCode::PackageInstallConflict`]. [`PackageReplacePolicy::AllowNewerVersion`]
/// allows replacing an existing package only when the incoming
/// [`PackageVersion`] is strictly newer under the store's deterministic version
/// ordering: build metadata after `+` is ignored, dot-separated main and
/// pre-release identifiers compare numerically when both are ASCII digits and
/// lexicographically otherwise (a numeric identifier sorts before a
/// non-numeric one), a shorter identifier list sorts before a longer one when
/// all shared identifiers are equal, and a release sorts after a pre-release
/// with the same main version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PackageReplacePolicy {
    /// Reject any package id that is already installed.
    #[default]
    RejectExisting,
    /// Replace an existing package only when the incoming version is strictly
    /// newer under the documented version ordering.
    AllowNewerVersion,
}

/// One validated package directory currently present in a [`PackageStore`]
/// root.
///
/// The descriptor owns the validated `manifest/v1` manifest and the canonical
/// package root directory. It carries no Lua realm, provider, capability grant
/// or frontend handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledPackage {
    manifest: PackageManifest,
    package_root: PathBuf,
}

impl InstalledPackage {
    fn new(manifest: PackageManifest, package_root: PathBuf) -> Self {
        Self {
            manifest,
            package_root,
        }
    }

    /// Returns the validated `manifest/v1` manifest.
    pub fn manifest(&self) -> &PackageManifest {
        &self.manifest
    }

    /// Returns the installed package identity.
    pub fn id(&self) -> &PackageId {
        self.manifest.id()
    }

    /// Returns the installed package version.
    pub fn version(&self) -> &PackageVersion {
        self.manifest.package_version()
    }

    /// Returns the installed package kind.
    pub fn kind(&self) -> PackageKind {
        self.manifest.kind()
    }

    /// Returns the canonical package directory under the store root.
    pub fn package_root(&self) -> &Path {
        &self.package_root
    }
}

/// Host-owned local package installation and uninstallation store for one
/// package root.
///
/// The store root must already exist as a real directory and is canonicalized
/// when the store is opened. Clones and separately opened stores for the same
/// canonical root share one per-root mutation lock, so concurrent installs,
/// uninstalls and catalog reads serialize while operations on different roots
/// proceed independently. All operations validate manifests and paths without
/// executing package code or contacting a network.
#[derive(Clone)]
pub struct PackageStore {
    root: PathBuf,
    limits: PackageInstallLimits,
    lock: Arc<Mutex<()>>,
}

impl PackageStore {
    /// Opens a package store over `root` with the default installation limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::PackageRootInvalid`] when `root` is missing,
    /// unreadable, not a directory or a symlink, and
    /// [`RuntimeErrorCode::PackageInstallFailed`] when the per-root lock
    /// registry is unavailable.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, RuntimeError> {
        Self::open_with_limits(root, PackageInstallLimits::default())
    }

    /// Opens a package store over `root` with explicit installation limits.
    ///
    /// # Errors
    ///
    /// Returns the same structured failures as [`PackageStore::open`].
    pub fn open_with_limits(
        root: impl Into<PathBuf>,
        limits: PackageInstallLimits,
    ) -> Result<Self, RuntimeError> {
        let canonical_root = canonical_package_root(&root.into())?;
        let lock = shared_root_lock(&canonical_root)?;
        Ok(Self {
            root: canonical_root,
            limits,
            lock,
        })
    }

    /// Returns the canonical package root directory managed by this store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the installation limits enforced by this store.
    pub fn limits(&self) -> PackageInstallLimits {
        self.limits
    }

    /// Installs one validated local package directory, rejecting an existing
    /// package id.
    ///
    /// This is the default [`PackageReplacePolicy::RejectExisting`] behavior
    /// of [`PackageStore::install_directory_with_policy`].
    ///
    /// # Errors
    ///
    /// Returns the same structured failures as
    /// [`PackageStore::install_directory_with_policy`].
    pub fn install_directory(&self, source: &Path) -> Result<InstalledPackage, RuntimeError> {
        self.install_directory_with_policy(source, PackageReplacePolicy::RejectExisting)
    }

    /// Installs one validated local package directory under `policy`.
    ///
    /// The source must be a real directory outside the store root (neither the
    /// root itself, inside it, nor an ancestor of it). The manifest, confined
    /// entry and every source file are validated within the store limits before
    /// any filesystem mutation, copied into a hidden staging directory inside
    /// the canonical store root, revalidated and atomically renamed to
    /// `<root>/<package-id>`. On failure the hidden staging directory is
    /// removed and any previous installation stays intact.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::PackageInstallInvalid`] for an invalid,
    /// escaping, overlapping or oversized source tree,
    /// [`RuntimeErrorCode::PackageInstallConflict`] for a rejected duplicate
    /// id or occupied target directory, [`RuntimeErrorCode::PackageInstallFailed`]
    /// for a staging, copy, rename or rollback failure,
    /// [`RuntimeErrorCode::PackageRootInvalid`] for an unusable store root and
    /// existing discovery codes when the root's package layout or ids are
    /// already invalid.
    pub fn install_directory_with_policy(
        &self,
        source: &Path,
        policy: PackageReplacePolicy,
    ) -> Result<InstalledPackage, RuntimeError> {
        let _guard = self.acquire_lock()?;
        self.ensure_root_usable()?;
        let source_root = canonical_source_directory(source)?;
        ensure_source_outside_store(&source_root, &self.root)?;
        let validated = validate_package_tree(
            &source_root,
            &self.limits,
            RuntimeErrorCode::PackageInstallInvalid,
        )?;
        let staging = create_staged_directory(&self.root, INSTALL_STAGING_PREFIX)?;
        copy_validated_tree(&source_root, staging.path(), &validated, &self.limits)?;
        self.commit_staged_package(staging, policy)
    }

    /// Lists every validated package directory currently present under the
    /// store root in ascending package id order.
    ///
    /// The read takes the per-root lock and runs fail-closed discovery, so it
    /// observes a consistent catalog and never executes package code.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::PackageRootInvalid`] for an unusable store
    /// root, existing discovery codes for an invalid package layout, duplicate
    /// id or malformed package in the root, and
    /// [`RuntimeErrorCode::PackageInstallFailed`] when the lock is poisoned.
    pub fn list(&self) -> Result<Vec<InstalledPackage>, RuntimeError> {
        let _guard = self.acquire_lock()?;
        self.ensure_root_usable()?;
        let catalog = discover_packages(std::slice::from_ref(&self.root))?;
        Ok(catalog
            .packages()
            .iter()
            .map(|package| {
                InstalledPackage::new(
                    package.manifest().clone(),
                    package.package_root().to_path_buf(),
                )
            })
            .collect())
    }

    /// Looks up one validated package by id under the store root.
    ///
    /// # Errors
    ///
    /// Returns the same structured lock, root and discovery failures as
    /// [`PackageStore::list`].
    pub fn lookup(&self, id: &PackageId) -> Result<Option<InstalledPackage>, RuntimeError> {
        let _guard = self.acquire_lock()?;
        self.ensure_root_usable()?;
        let catalog = discover_packages(std::slice::from_ref(&self.root))?;
        Ok(catalog.get(id).map(|package| {
            InstalledPackage::new(
                package.manifest().clone(),
                package.package_root().to_path_buf(),
            )
        }))
    }

    /// Uninstalls one package by id from the store root.
    ///
    /// Discovery revalidates the package directory under the canonical root
    /// before removal; the exact direct child package directory is renamed to
    /// a hidden trash directory inside the root and then removed. No parent
    /// directory, other package or symlink target is deleted. The operation is
    /// effect-idempotent: repeating it returns the same structured
    /// [`RuntimeErrorCode::PackageInstallNotFound`] failure without changing
    /// the root.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::PackageInstallNotFound`] when `id` is not a
    /// validated package under the root, [`RuntimeErrorCode::PackageInstallFailed`]
    /// for a lock, rename or removal failure, and the existing root or
    /// discovery failures for an unusable root or invalid package layout.
    pub fn uninstall(&self, id: &PackageId) -> Result<InstalledPackage, RuntimeError> {
        let _guard = self.acquire_lock()?;
        self.ensure_root_usable()?;
        let catalog = discover_packages(std::slice::from_ref(&self.root))?;
        let package = match catalog.get(id) {
            Some(package) => package,
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageInstallNotFound,
                    format!(
                        "package `{id}` is not installed under package root `{}`",
                        self.root.display()
                    ),
                ))
            }
        };
        let package_root = package.package_root().to_path_buf();
        if package_root.parent() != Some(self.root.as_path()) {
            return Err(install_failed(format!(
                "package `{id}` directory `{}` is not a direct child of package root `{}`",
                package_root.display(),
                self.root.display()
            )));
        }
        let metadata = fs::symlink_metadata(&package_root).map_err(|error| {
            install_failed(format!(
                "cannot inspect package directory `{}`: {error}",
                package_root.display()
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(install_failed(format!(
                "package directory `{}` must be a real directory",
                package_root.display()
            )));
        }
        let trash = unique_hidden_path(&self.root, INSTALL_TRASH_PREFIX)?;
        fs::rename(&package_root, &trash).map_err(|error| {
            install_failed(format!(
                "cannot remove package `{id}` directory `{}`: {error}",
                package_root.display()
            ))
        })?;
        remove_tree_checked(&trash).map_err(|error| {
            install_failed(format!(
                "package `{id}` was moved out of the package root but its trash directory `{}` could not be removed: {error}",
                trash.display()
            ))
        })?;
        Ok(InstalledPackage::new(
            package.manifest().clone(),
            package_root,
        ))
    }

    pub(super) fn install_from_luarocks(
        &self,
        request: &LuaRocksRequest,
        policy: PackageReplacePolicy,
        runner: &dyn LuaRocksRunner,
    ) -> Result<InstalledPackage, RuntimeError> {
        let _guard = self.acquire_lock()?;
        self.ensure_root_usable()?;
        let runner_staging = create_staged_directory(&self.root, LUAROCKS_STAGING_PREFIX)?;
        runner
            .materialize(request, runner_staging.path())
            .map_err(LuaRocksError::into_runtime_error)?;
        let metadata = fs::symlink_metadata(runner_staging.path()).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::LuaRocksFailed,
                format!(
                    "LuaRocks staging directory `{}` is unavailable after materialization: {error}",
                    runner_staging.path().display()
                ),
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::LuaRocksRejected,
                format!(
                    "LuaRocks runner replaced staging `{}` with a non-directory or symlink entry",
                    runner_staging.path().display()
                ),
            ));
        }
        let package_staging = create_staged_directory(&self.root, INSTALL_STAGING_PREFIX)?;
        map_luarocks_tree(runner_staging.path(), package_staging.path(), &self.limits)?;
        drop(runner_staging);
        self.commit_staged_package(package_staging, policy)
    }

    fn commit_staged_package(
        &self,
        mut staging: StagedDirectory,
        policy: PackageReplacePolicy,
    ) -> Result<InstalledPackage, RuntimeError> {
        let validated = validate_package_tree(
            staging.path(),
            &self.limits,
            RuntimeErrorCode::PackageInstallInvalid,
        )?;
        let id = validated.manifest.id().clone();
        let version = validated.manifest.package_version().clone();
        let catalog = discover_packages(std::slice::from_ref(&self.root))?;
        let existing = catalog.get(&id);
        if let Some(existing) = existing {
            match policy {
                PackageReplacePolicy::RejectExisting => {
                    return Err(install_conflict(format!(
                        "package `{id}` is already installed at `{}`",
                        existing.package_root().display()
                    )));
                }
                PackageReplacePolicy::AllowNewerVersion => {
                    let existing_version = existing.manifest().package_version();
                    if compare_versions(&version, existing_version) != Ordering::Greater {
                        return Err(install_conflict(format!(
                            "package `{id}` version `{version}` is not newer than installed version `{existing_version}` under the allow-newer replace policy"
                        )));
                    }
                }
            }
        }
        let target = self.root.join(id.as_str());
        ensure_target_available(&target, existing.map(|package| package.package_root()))?;
        if let Some(existing) = existing {
            let existing_root = existing.package_root().to_path_buf();
            if existing_root.parent() != Some(self.root.as_path()) {
                return Err(install_failed(format!(
                    "installed package `{id}` directory `{}` is not a direct child of package root `{}`",
                    existing_root.display(),
                    self.root.display()
                )));
            }
            replace_committed_package(&mut staging, &self.root, &existing_root, &target)?;
        } else {
            fs::rename(staging.path(), &target).map_err(|error| {
                install_failed(format!(
                    "cannot commit package `{id}` at `{}`: {error}",
                    target.display()
                ))
            })?;
            staging.disarm();
        }
        Ok(InstalledPackage::new(validated.manifest, target))
    }

    fn acquire_lock(&self) -> Result<MutexGuard<'_, ()>, RuntimeError> {
        match self.lock.lock() {
            Ok(guard) => Ok(guard),
            Err(_) => Err(install_failed(format!(
                "package store lock for `{}` is poisoned",
                self.root.display()
            ))),
        }
    }

    fn ensure_root_usable(&self) -> Result<(), RuntimeError> {
        let metadata = fs::symlink_metadata(&self.root).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::PackageRootInvalid,
                format!(
                    "package root `{}` is unavailable: {error}",
                    self.root.display()
                ),
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::PackageRootInvalid,
                format!(
                    "package root `{}` must be a real directory",
                    self.root.display()
                ),
            ));
        }
        Ok(())
    }
}

struct ValidatedPackage {
    manifest: PackageManifest,
    directories: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

struct StagedDirectory {
    path: PathBuf,
    armed: bool,
}

impl StagedDirectory {
    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedDirectory {
    fn drop(&mut self) {
        if self.armed {
            remove_tree_best_effort(&self.path);
        }
    }
}

fn shared_root_lock(canonical_root: &Path) -> Result<Arc<Mutex<()>>, RuntimeError> {
    let registry = ROOT_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut registry_guard = registry.lock().map_err(|_| {
        install_failed("the package store lock registry is poisoned; no root lock is available")
    })?;
    registry_guard.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = registry_guard.get(canonical_root).and_then(Weak::upgrade) {
        return Ok(existing);
    }
    let lock = Arc::new(Mutex::new(()));
    let _previous = registry_guard.insert(canonical_root.to_path_buf(), Arc::downgrade(&lock));
    Ok(lock)
}

fn canonical_source_directory(source: &Path) -> Result<PathBuf, RuntimeError> {
    let metadata = fs::symlink_metadata(source).map_err(|error| {
        install_invalid(format!(
            "package installation source `{}` is unavailable: {error}",
            source.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(install_invalid(format!(
            "package installation source `{}` must be a real directory, not a symlink",
            source.display()
        )));
    }
    fs::canonicalize(source).map_err(|error| {
        install_invalid(format!(
            "package installation source `{}` is unavailable: {error}",
            source.display()
        ))
    })
}

fn ensure_source_outside_store(source_root: &Path, store_root: &Path) -> Result<(), RuntimeError> {
    if source_root == store_root
        || source_root.starts_with(store_root)
        || store_root.starts_with(source_root)
    {
        return Err(install_invalid(format!(
            "package installation source `{}` must be outside package root `{}` and must not contain it",
            source_root.display(),
            store_root.display()
        )));
    }
    Ok(())
}

/// One package tree walked and validated under the shared installation bounds.
///
/// Discovery and local installation both consume this result so they enforce
/// the same hidden-entry, entry-name, symlink, strict-entry, Lua-syntax and
/// file, directory, byte, path and depth limits.
pub(super) struct WalkedPackageTree {
    pub(super) canonical_root: PathBuf,
    pub(super) directories: Vec<PathBuf>,
    pub(super) files: Vec<PathBuf>,
    pub(super) manifest_source: String,
}

/// Walks and validates one package tree without executing package code.
///
/// `code` classifies every structural failure so discovery reports
/// `PACKAGE_LAYOUT_INVALID` while installation reports `PACKAGE_INSTALL_INVALID`.
pub(super) fn walk_package_tree(
    root: &Path,
    limits: &PackageInstallLimits,
    code: RuntimeErrorCode,
) -> Result<WalkedPackageTree, RuntimeError> {
    let metadata = fs::symlink_metadata(root).map_err(|error| {
        runtime_error(
            code,
            format!("package root `{}` is unavailable: {error}", root.display()),
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(runtime_error(
            code,
            format!(
                "package root `{}` must be a real directory, not a symlink",
                root.display()
            ),
        ));
    }
    let canonical_root = fs::canonicalize(root).map_err(|error| {
        runtime_error(
            code,
            format!("package root `{}` is unavailable: {error}", root.display()),
        )
    })?;
    let mut pending = vec![(PathBuf::new(), 0usize)];
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut manifest_source: Option<String> = None;
    while let Some((relative_dir, depth)) = pending.pop() {
        let absolute_dir = canonical_root.join(&relative_dir);
        let entries = read_directory_sorted(&absolute_dir, code)?;
        let mut child_directories = Vec::new();
        for entry in entries {
            let name = entry.file_name().into_string().map_err(|_| {
                runtime_error(
                    code,
                    format!(
                        "package `{}` contains a non-UTF-8 entry name under `{}`",
                        canonical_root.display(),
                        relative_dir.display()
                    ),
                )
            })?;
            validate_package_entry_name(&name, code)?;
            let relative = relative_dir.join(&name);
            let relative_text = relative_path_text(&relative).ok_or_else(|| {
                runtime_error(
                    code,
                    format!(
                        "package entry `{}` is not a relative path",
                        relative.display()
                    ),
                )
            })?;
            if relative_text.len() > limits.max_path_bytes {
                return Err(runtime_error(
                    code,
                    format!(
                        "package entry `{relative_text}` exceeds the {} byte path limit",
                        limits.max_path_bytes
                    ),
                ));
            }
            let entry_path = entry.path();
            let file_type = entry.file_type().map_err(|error| {
                runtime_error(
                    code,
                    format!(
                        "package entry `{}` could not be inspected: {error}",
                        entry_path.display()
                    ),
                )
            })?;
            if file_type.is_symlink() {
                return Err(runtime_error(
                    code,
                    format!(
                        "package `{}` contains symlink `{relative_text}`; package sources must be regular files inside the package root",
                        canonical_root.display()
                    ),
                ));
            }
            if file_type.is_dir() {
                let child_depth = depth.saturating_add(1);
                if child_depth > limits.max_depth {
                    return Err(runtime_error(
                        code,
                        format!(
                            "package entry `{relative_text}` exceeds the maximum depth of {}",
                            limits.max_depth
                        ),
                    ));
                }
                if directories.len() >= limits.max_directories {
                    return Err(runtime_error(
                        code,
                        format!(
                            "package `{}` exceeds the maximum of {} directories",
                            canonical_root.display(),
                            limits.max_directories
                        ),
                    ));
                }
                directories.push(relative.clone());
                child_directories.push((relative, child_depth));
                continue;
            }
            if !file_type.is_file() {
                return Err(runtime_error(
                    code,
                    format!(
                        "package `{}` contains unsupported entry `{relative_text}`",
                        canonical_root.display()
                    ),
                ));
            }
            if files.len() >= limits.max_files {
                return Err(runtime_error(
                    code,
                    format!(
                        "package `{}` exceeds the maximum of {} files",
                        canonical_root.display(),
                        limits.max_files
                    ),
                ));
            }
            let metadata = fs::symlink_metadata(&entry_path).map_err(|error| {
                runtime_error(
                    code,
                    format!("package entry `{relative_text}` could not be inspected: {error}"),
                )
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(runtime_error(
                    code,
                    format!("package entry `{relative_text}` must be a regular file"),
                ));
            }
            if metadata.len() > limits.max_file_bytes {
                return Err(runtime_error(
                    code,
                    format!(
                        "package file `{relative_text}` exceeds the {} byte file limit",
                        limits.max_file_bytes
                    ),
                ));
            }
            total_bytes = total_bytes.checked_add(metadata.len()).ok_or_else(|| {
                runtime_error(
                    code,
                    format!(
                        "package `{}` byte total overflowed",
                        canonical_root.display()
                    ),
                )
            })?;
            if total_bytes > limits.max_total_bytes {
                return Err(runtime_error(
                    code,
                    format!(
                        "package `{}` exceeds the {} byte total limit",
                        canonical_root.display(),
                        limits.max_total_bytes
                    ),
                ));
            }
            if relative == Path::new(PACKAGE_MANIFEST_FILE) {
                let bytes = read_bounded_file(&entry_path, limits.max_file_bytes, code)?;
                manifest_source = Some(String::from_utf8(bytes).map_err(|_| {
                    runtime_error(
                        code,
                        format!("package manifest `{relative_text}` is not valid UTF-8"),
                    )
                })?);
                files.push(relative);
                continue;
            }
            if entry_path.extension().and_then(|value| value.to_str()) != Some("lua") {
                return Err(runtime_error(
                    code,
                    format!(
                        "package entry `{relative_text}` is not supported; packages accept only `{PACKAGE_MANIFEST_FILE}` at the package root and `.lua` Lua 5.4 sources (native modules, bytecode files and rockspecs are rejected)"
                    ),
                ));
            }
            let bytes = read_bounded_file(&entry_path, limits.max_file_bytes, code)?;
            let source = String::from_utf8(bytes).map_err(|_| {
                runtime_error(
                    code,
                    format!("package Lua source `{relative_text}` is not valid UTF-8 text"),
                )
            })?;
            validate_lua_source(&source).map_err(|error| {
                runtime_error(
                    code,
                    format!("package Lua source `{relative_text}` is invalid: {error}"),
                )
            })?;
            files.push(relative);
        }
        for child in child_directories.into_iter().rev() {
            pending.push(child);
        }
    }
    let manifest_source = match manifest_source {
        Some(content) => content,
        None => {
            return Err(runtime_error(
                code,
                format!(
                    "package `{}` must contain `{PACKAGE_MANIFEST_FILE}` at its root",
                    canonical_root.display()
                ),
            ))
        }
    };
    directories.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    files.sort();
    Ok(WalkedPackageTree {
        canonical_root,
        directories,
        files,
        manifest_source,
    })
}

fn validate_package_tree(
    root: &Path,
    limits: &PackageInstallLimits,
    code: RuntimeErrorCode,
) -> Result<ValidatedPackage, RuntimeError> {
    let tree = walk_package_tree(root, limits, code)?;
    let manifest = PackageManifest::parse_str(&tree.manifest_source).map_err(|error| {
        runtime_error(
            code,
            format!(
                "package `{}` manifest `{PACKAGE_MANIFEST_FILE}` failed manifest/v1 parsing: [{}] {}",
                tree.canonical_root.display(),
                error.code(),
                error.message()
            ),
        )
    })?;
    manifest.validate().map_err(|error| {
        runtime_error(
            code,
            format!(
                "package `{}` manifest `{PACKAGE_MANIFEST_FILE}` failed validation: [{}] {}",
                tree.canonical_root.display(),
                error.code(),
                error.message()
            ),
        )
    })?;
    let entry = manifest
        .resolve_entry(&tree.canonical_root)
        .map_err(|error| {
            runtime_error(
                code,
                format!(
                    "package `{}` entry `{}` is not confined: [{}] {}",
                    tree.canonical_root.display(),
                    manifest.entry().as_str(),
                    error.code(),
                    error.message()
                ),
            )
        })?;
    if entry.as_path().extension().and_then(|value| value.to_str()) != Some("lua") {
        return Err(runtime_error(
            code,
            format!(
                "package `{}` entry `{}` must name a `.lua` source file",
                tree.canonical_root.display(),
                manifest.entry().as_str()
            ),
        ));
    }
    let entry_relative = entry
        .as_path()
        .strip_prefix(&tree.canonical_root)
        .map_err(|_| {
            runtime_error(
                code,
                format!(
                    "package entry `{}` resolves outside package root `{}`",
                    manifest.entry().as_str(),
                    tree.canonical_root.display()
                ),
            )
        })?;
    if !tree.files.iter().any(|file| file == entry_relative) {
        return Err(runtime_error(
            code,
            format!(
                "package entry `{}` is not a supported Lua source under package root `{}`",
                manifest.entry().as_str(),
                tree.canonical_root.display()
            ),
        ));
    }
    Ok(ValidatedPackage {
        manifest,
        directories: tree.directories,
        files: tree.files,
    })
}

fn copy_validated_tree(
    source_root: &Path,
    target_root: &Path,
    validated: &ValidatedPackage,
    limits: &PackageInstallLimits,
) -> Result<(), RuntimeError> {
    for directory in &validated.directories {
        let source_directory = source_root.join(directory);
        let metadata = fs::symlink_metadata(&source_directory).map_err(|error| {
            install_failed(format!(
                "cannot inspect source directory `{}`: {error}",
                source_directory.display()
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(install_invalid(format!(
                "package source directory `{}` changed during installation",
                source_directory.display()
            )));
        }
        let target_directory = target_root.join(directory);
        fs::create_dir(&target_directory).map_err(|error| {
            install_failed(format!(
                "cannot create staged directory `{}`: {error}",
                target_directory.display()
            ))
        })?;
    }
    let mut total_bytes = 0u64;
    for file in &validated.files {
        let source_file = source_root.join(file);
        let metadata = fs::symlink_metadata(&source_file).map_err(|error| {
            install_failed(format!(
                "cannot inspect source file `{}`: {error}",
                source_file.display()
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(install_invalid(format!(
                "package source file `{}` changed during installation",
                source_file.display()
            )));
        }
        let bytes = read_bounded_file(
            &source_file,
            limits.max_file_bytes,
            RuntimeErrorCode::PackageInstallFailed,
        )?;
        let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        total_bytes = total_bytes
            .checked_add(byte_len)
            .ok_or_else(|| install_failed("staged package byte total overflowed during copy"))?;
        if total_bytes > limits.max_total_bytes {
            return Err(install_invalid(format!(
                "package source exceeds the {} byte total limit during copy",
                limits.max_total_bytes
            )));
        }
        let target_file = target_root.join(file);
        fs::write(&target_file, bytes).map_err(|error| {
            install_failed(format!(
                "cannot write staged file `{}`: {error}",
                target_file.display()
            ))
        })?;
    }
    Ok(())
}

fn ensure_target_available(
    target: &Path,
    existing_root: Option<&Path>,
) -> Result<(), RuntimeError> {
    match existing_root {
        Some(existing) if existing == target => {
            let metadata = fs::symlink_metadata(target).map_err(|error| {
                install_failed(format!(
                    "cannot inspect installed package directory `{}`: {error}",
                    target.display()
                ))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(install_failed(format!(
                    "installed package directory `{}` must be a real directory",
                    target.display()
                )));
            }
            Ok(())
        }
        _ => match fs::symlink_metadata(target) {
            Ok(_) => Err(install_conflict(format!(
                "package target directory `{}` already exists and is not the installed package for this id",
                target.display()
            ))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(install_failed(format!(
                "cannot inspect package target directory `{}`: {error}",
                target.display()
            ))),
        },
    }
}

fn replace_committed_package(
    staging: &mut StagedDirectory,
    store_root: &Path,
    existing_root: &Path,
    target: &Path,
) -> Result<(), RuntimeError> {
    let backup = unique_hidden_path(store_root, INSTALL_BACKUP_PREFIX)?;
    fs::rename(existing_root, &backup).map_err(|error| {
        install_failed(format!(
            "cannot move installed package directory `{}` aside for replacement: {error}",
            existing_root.display()
        ))
    })?;
    match fs::rename(staging.path(), target) {
        Ok(()) => {
            staging.disarm();
            remove_tree_checked(&backup).map_err(|error| {
                install_failed(format!(
                    "package `{}` was committed but the previous package backup `{}` could not be removed: {error}",
                    target.display(),
                    backup.display()
                ))
            })?;
            Ok(())
        }
        Err(commit_error) => match fs::rename(&backup, existing_root) {
            Ok(()) => Err(install_failed(format!(
                "cannot commit package directory `{}`: {commit_error}; the previous installation was restored",
                target.display()
            ))),
            Err(rollback_error) => Err(install_failed(format!(
                "cannot commit package directory `{}`: {commit_error}; restoring previous installation `{}` failed: {rollback_error}",
                target.display(),
                existing_root.display()
            ))),
        },
    }
}

pub(super) fn validate_package_entry_name(
    name: &str,
    code: RuntimeErrorCode,
) -> Result<(), RuntimeError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(runtime_error(
            code,
            format!("package entry name `{name}` is invalid"),
        ));
    }
    if name.starts_with('.') {
        return Err(runtime_error(
            code,
            format!("package entry `{name}` is hidden; hidden entries are not allowed in packages"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(runtime_error(
            code,
            format!("package entry `{name}` contains a control character"),
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return Err(runtime_error(
            code,
            format!("package entry `{name}` must be one relative path segment without `:`"),
        ));
    }
    if name.trim() != name {
        return Err(runtime_error(
            code,
            format!("package entry `{name}` must not have surrounding whitespace"),
        ));
    }
    Ok(())
}

pub(super) fn relative_path_text(path: &Path) -> Option<String> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => segments.push(segment.to_str()?),
            _ => return None,
        }
    }
    Some(segments.join("/"))
}

pub(super) fn read_directory_sorted(
    path: &Path,
    code: RuntimeErrorCode,
) -> Result<Vec<fs::DirEntry>, RuntimeError> {
    let read = fs::read_dir(path).map_err(|error| {
        runtime_error(
            code,
            format!("directory `{}` could not be read: {error}", path.display()),
        )
    })?;
    let mut entries = Vec::new();
    for entry in read {
        entries.push(entry.map_err(|error| {
            runtime_error(
                code,
                format!(
                    "directory `{}` entry could not be read: {error}",
                    path.display()
                ),
            )
        })?);
    }
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

pub(super) fn read_bounded_file(
    path: &Path,
    max_bytes: u64,
    code: RuntimeErrorCode,
) -> Result<Vec<u8>, RuntimeError> {
    let file = File::open(path).map_err(|error| {
        runtime_error(code, format!("cannot open `{}`: {error}", path.display()))
    })?;
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(|error| {
        runtime_error(code, format!("cannot read `{}`: {error}", path.display()))
    })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(runtime_error(
            code,
            format!(
                "`{}` exceeds the {max_bytes} byte file limit",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

fn create_staged_directory(root: &Path, prefix: &str) -> Result<StagedDirectory, RuntimeError> {
    for _ in 0..HIDDEN_PATH_ATTEMPTS {
        let path = next_hidden_path(root, prefix);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(StagedDirectory { path, armed: true }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(install_failed(format!(
                    "cannot create hidden staging directory in `{}`: {error}",
                    root.display()
                )))
            }
        }
    }
    Err(install_failed(format!(
        "cannot allocate a unique hidden staging directory in `{}`",
        root.display()
    )))
}

fn unique_hidden_path(root: &Path, prefix: &str) -> Result<PathBuf, RuntimeError> {
    for _ in 0..HIDDEN_PATH_ATTEMPTS {
        let path = next_hidden_path(root, prefix);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Ok(_) => continue,
            Err(error) => {
                return Err(install_failed(format!(
                    "cannot allocate a hidden path in `{}`: {error}",
                    root.display()
                )))
            }
        }
    }
    Err(install_failed(format!(
        "cannot allocate a unique hidden path in `{}`",
        root.display()
    )))
}

fn next_hidden_path(root: &Path, prefix: &str) -> PathBuf {
    let counter = NEXT_HIDDEN_PATH.fetch_add(1, AtomicOrdering::Relaxed);
    root.join(format!("{prefix}-{}-{counter}", std::process::id()))
}

fn remove_tree_checked(path: &Path) -> Result<(), std::io::Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => fs::remove_file(path),
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_tree_best_effort(path: &Path) {
    let _ = remove_tree_checked(path);
}

fn compare_versions(left: &PackageVersion, right: &PackageVersion) -> Ordering {
    let left = VersionOrder::parse(left.as_str());
    let right = VersionOrder::parse(right.as_str());
    left.cmp(&right)
}

struct VersionOrder<'a> {
    main: Vec<&'a str>,
    pre_release: Option<Vec<&'a str>>,
}

impl<'a> VersionOrder<'a> {
    fn parse(version: &'a str) -> Self {
        let without_build = version.split('+').next().unwrap_or(version);
        match without_build.split_once('-') {
            Some((main, pre_release)) => Self {
                main: main.split('.').collect(),
                pre_release: Some(pre_release.split('.').collect()),
            },
            None => Self {
                main: without_build.split('.').collect(),
                pre_release: None,
            },
        }
    }
}

impl PartialEq for VersionOrder<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for VersionOrder<'_> {}

impl Ord for VersionOrder<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let main = compare_identifiers(&self.main, &other.main);
        if main != Ordering::Equal {
            return main;
        }
        match (&self.pre_release, &other.pre_release) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => compare_identifiers(left, right),
        }
    }
}

impl PartialOrd for VersionOrder<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_identifiers(left: &[&str], right: &[&str]) -> Ordering {
    for (left_identifier, right_identifier) in left.iter().zip(right.iter()) {
        let ordering = compare_identifier(left_identifier, right_identifier);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn compare_identifier(left: &str, right: &str) -> Ordering {
    let left_numeric = is_ascii_digits(left);
    let right_numeric = is_ascii_digits(right);
    match (left_numeric, right_numeric) {
        (true, true) => {
            let left_trimmed = trim_leading_zeros(left);
            let right_trimmed = trim_leading_zeros(right);
            left_trimmed
                .len()
                .cmp(&right_trimmed.len())
                .then_with(|| left_trimmed.cmp(right_trimmed))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => left.cmp(right),
    }
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn trim_leading_zeros(text: &str) -> &str {
    let trimmed = text.trim_start_matches('0');
    if trimmed.is_empty() {
        "0"
    } else {
        trimmed
    }
}

fn runtime_error(code: RuntimeErrorCode, message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(code, message)
}

fn install_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::PackageInstallInvalid, message)
}

fn install_conflict(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::PackageInstallConflict, message)
}

fn install_failed(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::PackageInstallFailed, message)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    use super::*;

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    struct TestDirectory {
        path: PathBuf,
    }

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let counter = NEXT_TEST_DIRECTORY.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "freya-runtime-install-unit-{label}-{}-{counter}",
                std::process::id()
            ));
            if let Err(error) = fs::create_dir_all(&path) {
                panic!("cannot create test directory `{}`: {error}", path.display());
            }
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn assert_no_hidden_entries(root: &Path) {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) => panic!("cannot read test root `{}`: {error}", root.display()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => panic!("cannot read test root entry: {error}"),
            };
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => panic!("test root entry must be UTF-8"),
            };
            assert!(
                !name.starts_with('.'),
                "test root must not retain hidden staging or backup entries: {name}"
            );
        }
    }

    #[test]
    fn replacing_a_package_restores_the_previous_directory_when_commit_rename_fails() {
        let directory = TestDirectory::new("rollback");
        let root = directory.path();
        let existing = root.join("old-package");
        let staging = root.join(".freya-install-staging-test");
        let target = root.join("freya.install.rollback");
        for (path, file, content) in [
            (&existing, "old.lua", "return 'old'\n"),
            (&staging, "new.lua", "return 'new'\n"),
            (&target, "occupied.lua", "return 'occupied'\n"),
        ] {
            if let Err(error) = fs::create_dir_all(path) {
                panic!("cannot create `{}`: {error}", path.display());
            }
            if let Err(error) = fs::write(path.join(file), content) {
                panic!("cannot write `{}`: {error}", path.display());
            }
        }
        let mut staged = StagedDirectory {
            path: staging.clone(),
            armed: true,
        };
        let result = replace_committed_package(&mut staged, root, &existing, &target);
        drop(staged);
        assert!(
            result.is_err(),
            "committing onto an occupied target must fail and roll back"
        );
        assert!(existing.join("old.lua").is_file());
        assert!(target.join("occupied.lua").is_file());
        assert!(!staging.exists());
        assert_no_hidden_entries(root);
    }

    #[test]
    fn package_version_ordering_compares_numeric_release_and_prerelease_identifiers() {
        let compare = |left: &str, right: &str| {
            let left = match PackageVersion::new(left) {
                Ok(version) => version,
                Err(error) => panic!("invalid left test version: {error}"),
            };
            let right = match PackageVersion::new(right) {
                Ok(version) => version,
                Err(error) => panic!("invalid right test version: {error}"),
            };
            compare_versions(&left, &right)
        };
        assert_eq!(compare("1.0.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare("1.2.0", "1.10.0"), Ordering::Less);
        assert_eq!(compare("2.0.0-alpha.1", "2.0.0-alpha.2"), Ordering::Less);
        assert_eq!(compare("2.0.0-alpha.2", "2.0.0"), Ordering::Less);
        assert_eq!(compare("2.0.0", "2.0.0+build.5"), Ordering::Equal);
        assert_eq!(compare("1.0-alpha", "1.0.0"), Ordering::Less);
        assert_eq!(compare("1.0.a", "1.0.1"), Ordering::Greater);
    }
}
