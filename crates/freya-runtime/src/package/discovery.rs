//! Deterministic repository package discovery and manifest binding.
//!
//! Discovery scans configured package root directories without executing
//! package code. Each package root must be a real directory (not a symlink),
//! may contain an optional non-empty `README.md`, ignores hidden entries and
//! otherwise holds only package directories. Each package directory must
//! contain `app.toml` as a regular file at its root, parse and validate as
//! `manifest/v1`, resolve its declared entry inside the canonical package root
//! as a `.lua` regular file, contain no symlink or unsupported entry anywhere
//! and hold only readable, syntactically valid Lua 5.4 text files. Package ids
//! must be unique across every configured root.
//!
//! The scan returns owned descriptors carrying the validated manifest, the
//! canonical package root, the resolved entry path and the manifest-bound
//! [`LuaPackage`]. Discovery never executes a package entry or module and
//! never grants a capability; declared capabilities stay requests.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use freya_lua_host::validate_lua_source;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::lua::LuaPackage;
use crate::manifest::{PackageId, PackageKind, PackageManifest, ResolvedEntryPath};

/// File name of the package manifest at a package root.
pub const PACKAGE_MANIFEST_FILE: &str = "app.toml";

/// Documentation file allowed at a package root directory.
pub const PACKAGE_ROOT_README: &str = "README.md";

/// Repository package root directory names under a repository root.
pub const REPOSITORY_PACKAGE_ROOTS: [&str; 3] = ["bundles", "plugins", "skills"];

/// Maximum bytes read from one discovered root README or Lua source.
///
/// Discovery never reads a package text file without a bound. The bound matches
/// `PackageInstallLimits::DEFAULT_MAX_FILE_BYTES` so a package the local store
/// would reject is also rejected by discovery instead of being loaded into
/// host memory.
const MAX_DISCOVERED_TEXT_FILE_BYTES: u64 =
    super::install::PackageInstallLimits::DEFAULT_MAX_FILE_BYTES;

/// One package found and validated during discovery.
///
/// The descriptor owns the parsed manifest, the canonical package root, the
/// confined resolved entry path and the manifest-bound [`LuaPackage`]. It
/// carries no Lua realm, provider object, capability grant or frontend handle.
#[derive(Clone, Debug)]
pub struct DiscoveredPackage {
    manifest: PackageManifest,
    package_root: PathBuf,
    entry: ResolvedEntryPath,
    lua_package: LuaPackage,
}

impl DiscoveredPackage {
    /// Returns the validated `manifest/v1` manifest.
    pub fn manifest(&self) -> &PackageManifest {
        &self.manifest
    }

    /// Returns the canonical package root directory.
    pub fn package_root(&self) -> &Path {
        &self.package_root
    }

    /// Returns the confined canonical entry path.
    pub fn entry(&self) -> &ResolvedEntryPath {
        &self.entry
    }

    /// Returns the manifest-bound runtime Lua package.
    pub fn lua_package(&self) -> &LuaPackage {
        &self.lua_package
    }

    /// Returns the declared package identity.
    pub fn id(&self) -> &PackageId {
        self.manifest.id()
    }

    /// Returns the declared package role.
    pub fn kind(&self) -> PackageKind {
        self.manifest.kind()
    }

    /// Returns the host launcher label for this package.
    ///
    /// The label comes from manifest metadata `title` when present and falls
    /// back to the package id; it is host-owned display data and never names
    /// authority.
    pub fn launcher_title(&self) -> &str {
        match self.manifest.metadata().title() {
            Some(title) => title,
            None => self.manifest.id().as_str(),
        }
    }
}

/// The deterministic catalog of packages discovered across configured roots.
///
/// Packages stay sorted by package id regardless of root scan order, so
/// catalog listing, bundle selection and launcher composition are
/// deterministic. The catalog owns only validated package descriptors and the
/// canonical package roots that were scanned; it carries no Lua state or
/// runtime authority.
#[derive(Clone, Debug)]
pub struct DiscoveredPackages {
    roots: Vec<PathBuf>,
    packages: Vec<DiscoveredPackage>,
}

impl DiscoveredPackages {
    /// Returns the canonical scanned package roots in configured order.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Returns every discovered package in ascending package id order.
    pub fn packages(&self) -> &[DiscoveredPackage] {
        &self.packages
    }

    /// Returns whether no package was discovered.
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// Returns the discovered package with `id`, if present.
    pub fn get(&self, id: &PackageId) -> Option<&DiscoveredPackage> {
        self.packages
            .binary_search_by(|package| package.id().cmp(id))
            .ok()
            .map(|index| &self.packages[index])
    }
}

/// Returns the repository package root directory paths for `repository_root`.
///
/// The paths follow [`REPOSITORY_PACKAGE_ROOTS`] order (`bundles`, `plugins`,
/// `skills`). This helper only joins paths; it performs no filesystem access.
pub fn repository_package_roots(
    repository_root: &Path,
) -> [PathBuf; REPOSITORY_PACKAGE_ROOTS.len()] {
    REPOSITORY_PACKAGE_ROOTS.map(|name| repository_root.join(name))
}

/// Discovers and validates packages under configured package root directories.
///
/// Each root is scanned in the supplied order and its package directories are
/// visited in ascending file name order. Hidden entries are ignored and an
/// optional non-empty `README.md` is allowed at a root; every other entry must
/// be a real package directory. Empty roots are valid and yield no packages.
/// Every discovered manifest must parse and validate as `manifest/v1`, its
/// entry must resolve to a `.lua` regular file confined to the canonical
/// package root, the package tree must contain no symlink, special entry or
/// invalid Lua 5.4 source, no discovered root README or Lua source may exceed
/// `PackageInstallLimits::DEFAULT_MAX_FILE_BYTES` (discovery reads them with
/// that hard bound), and package ids must be unique across all roots.
///
/// Discovery executes no package code and grants no capability.
///
/// # Errors
///
/// Returns [`RuntimeErrorCode::PackageRootInvalid`] for a missing, unreadable,
/// non-directory or symlink package root, [`RuntimeErrorCode::PackageLayoutInvalid`]
/// for a stray root file, missing manifest file, symlink or unsupported package
/// entry, non-`.lua` entry or unreadable/invalid Lua source,
/// [`RuntimeErrorCode::PackageDuplicate`] for a duplicate package id, and the
/// manifest parser's `MANIFEST_*` failures for malformed, unsupported or
/// escaping manifests and entries.
pub fn discover_packages(roots: &[PathBuf]) -> Result<DiscoveredPackages, RuntimeError> {
    let mut canonical_roots = Vec::with_capacity(roots.len());
    let mut packages: BTreeMap<PackageId, DiscoveredPackage> = BTreeMap::new();
    for root in roots {
        let canonical_root = canonical_package_root(root)?;
        let package_directories = read_package_root(&canonical_root)?;
        canonical_roots.push(canonical_root);
        for directory in package_directories {
            let package = discover_package(&directory)?;
            let id = package.id().clone();
            if let Some(existing) = packages.get(&id) {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageDuplicate,
                    format!(
                        "package id `{id}` is declared by both `{}` and `{}`",
                        existing.package_root.display(),
                        package.package_root.display()
                    ),
                ));
            }
            let _previous = packages.insert(id, package);
        }
    }
    Ok(DiscoveredPackages {
        roots: canonical_roots,
        packages: packages.into_values().collect(),
    })
}

/// Discovers and validates packages under the three repository package roots.
///
/// This convenience expands `repository_root` with
/// [`repository_package_roots`] and delegates to [`discover_packages`], so
/// every repository root must exist as a real directory.
///
/// # Errors
///
/// Returns the same structured discovery, layout, duplicate and manifest
/// failures as [`discover_packages`].
pub fn discover_repository_packages(
    repository_root: &Path,
) -> Result<DiscoveredPackages, RuntimeError> {
    discover_packages(&repository_package_roots(repository_root))
}

/// Validates one package directory without executing package code and returns
/// its discovery descriptor.
///
/// This is the same validation [`discover_packages`] applies to a package
/// directory: a real non-symlink directory, a strict `manifest/v1` `app.toml`
/// at its root, a confined `.lua` entry, no symlink or unsupported tree entry
/// and syntactically valid Lua 5.4 sources throughout the tree. The runtime
/// hot reload path uses it to re-read a changed on-disk package root before
/// mounting the new generation, so an invalid tree never reaches the Lua host.
pub(crate) fn validate_package_directory(
    package_root: &Path,
) -> Result<DiscoveredPackage, RuntimeError> {
    discover_package(package_root)
}

fn discover_package(package_root: &Path) -> Result<DiscoveredPackage, RuntimeError> {
    let canonical_root = canonical_package_directory(package_root)?;
    let manifest_path = canonical_root.join(PACKAGE_MANIFEST_FILE);
    let manifest_metadata = fs::symlink_metadata(&manifest_path).map_err(|error| {
        layout_invalid(format!(
            "package `{}` must contain `{PACKAGE_MANIFEST_FILE}` at its root: {error}",
            canonical_root.display()
        ))
    })?;
    if manifest_metadata.file_type().is_symlink() || !manifest_metadata.is_file() {
        return Err(layout_invalid(format!(
            "package `{}` must contain `{PACKAGE_MANIFEST_FILE}` as a regular file at its root",
            canonical_root.display()
        )));
    }
    let manifest = PackageManifest::parse_file(&manifest_path)?;
    manifest.validate()?;
    let entry = manifest.resolve_entry(&canonical_root)?;
    if entry.as_path().extension().and_then(|value| value.to_str()) != Some("lua") {
        return Err(layout_invalid(format!(
            "package `{}` entry `{}` must name a `.lua` source file",
            canonical_root.display(),
            manifest.entry().as_str()
        )));
    }
    let lua_sources = scan_package_tree(&canonical_root)?;
    if !lua_sources.iter().any(|source| source == entry.as_path()) {
        return Err(layout_invalid(format!(
            "package `{}` entry `{}` is not a regular Lua source under the package root",
            canonical_root.display(),
            manifest.entry().as_str()
        )));
    }
    let lua_package =
        LuaPackage::from_resolved_manifest(manifest.clone(), &canonical_root, &entry)?;
    Ok(DiscoveredPackage {
        manifest,
        package_root: canonical_root,
        entry,
        lua_package,
    })
}

fn canonical_package_directory(package_root: &Path) -> Result<PathBuf, RuntimeError> {
    let normalized = normalized_path(package_root);
    let metadata = fs::symlink_metadata(&normalized).map_err(|error| {
        layout_invalid(format!(
            "package directory `{}` is unavailable: {error}",
            package_root.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(layout_invalid(format!(
            "package directory `{}` must be a real directory",
            package_root.display()
        )));
    }
    fs::canonicalize(&normalized).map_err(|error| {
        layout_invalid(format!(
            "package directory `{}` is unavailable: {error}",
            package_root.display()
        ))
    })
}

pub(super) fn canonical_package_root(root: &Path) -> Result<PathBuf, RuntimeError> {
    let normalized = normalized_path(root);
    let metadata = fs::symlink_metadata(&normalized).map_err(|error| {
        root_invalid(format!(
            "package root `{}` is unavailable: {error}",
            root.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(root_invalid(format!(
            "package root `{}` must be a real directory, not a symlink",
            root.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(root_invalid(format!(
            "package root `{}` is not a directory",
            root.display()
        )));
    }
    let canonical = fs::canonicalize(&normalized).map_err(|error| {
        root_invalid(format!(
            "package root `{}` is unavailable: {error}",
            root.display()
        ))
    })?;
    let canonical_metadata = fs::metadata(&canonical).map_err(|error| {
        root_invalid(format!(
            "package root `{}` is unavailable: {error}",
            root.display()
        ))
    })?;
    if !canonical_metadata.is_dir() {
        return Err(root_invalid(format!(
            "package root `{}` is not a directory",
            root.display()
        )));
    }
    Ok(canonical)
}

fn normalized_path(path: &Path) -> PathBuf {
    path.components().collect()
}

fn read_package_root(canonical_root: &Path) -> Result<Vec<PathBuf>, RuntimeError> {
    let entries = read_directory_sorted(canonical_root, true)?;
    let mut directories = Vec::new();
    for entry in entries {
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => {
                return Err(layout_invalid(format!(
                    "package root `{}` contains a non-UTF-8 entry name",
                    canonical_root.display()
                )));
            }
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            layout_invalid(format!(
                "package root entry `{}` could not be inspected: {error}",
                path.display()
            ))
        })?;
        if file_type.is_symlink() {
            return Err(layout_invalid(format!(
                "package root `{}` contains symlink `{name}`; packages must be real directories",
                canonical_root.display()
            )));
        }
        if file_type.is_dir() {
            directories.push(path);
            continue;
        }
        if file_type.is_file() {
            if name == PACKAGE_ROOT_README {
                let readme = read_bounded_text_file(&path, "package root README")?;
                if readme.trim().is_empty() {
                    return Err(layout_invalid(format!(
                        "`{}` must not be empty",
                        path.display()
                    )));
                }
                continue;
            }
            return Err(layout_invalid(format!(
                "package root `{}` contains stray file `{name}`; only `{PACKAGE_ROOT_README}` and package directories are allowed",
                canonical_root.display()
            )));
        }
        return Err(layout_invalid(format!(
            "package root `{}` contains unsupported entry `{name}`",
            canonical_root.display()
        )));
    }
    Ok(directories)
}

fn scan_package_tree(package_root: &Path) -> Result<Vec<PathBuf>, RuntimeError> {
    let mut pending = vec![package_root.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries = read_directory_sorted(&directory, false)?;
        for entry in entries {
            let path = entry.path();
            let file_type = entry.file_type().map_err(|error| {
                layout_invalid(format!(
                    "package entry `{}` could not be inspected: {error}",
                    path.display()
                ))
            })?;
            if file_type.is_symlink() {
                return Err(layout_invalid(format!(
                    "package `{}` contains symlink `{}`; package sources must stay regular files inside the package root",
                    package_root.display(),
                    path.display()
                )));
            }
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if file_type.is_file() {
                if path.extension().and_then(|value| value.to_str()) == Some("lua") {
                    let description = format!("package `{}` Lua source", package_root.display());
                    let source = read_bounded_text_file(&path, &description)?;
                    validate_lua_source(&source).map_err(|error| {
                        layout_invalid(format!(
                            "package `{}` Lua source `{}` is invalid: {error}",
                            package_root.display(),
                            path.display()
                        ))
                    })?;
                    sources.push(path);
                }
                continue;
            }
            return Err(layout_invalid(format!(
                "package `{}` contains unsupported entry `{}`",
                package_root.display(),
                path.display()
            )));
        }
    }
    sources.sort();
    Ok(sources)
}

fn read_directory_sorted(
    path: &Path,
    is_package_root: bool,
) -> Result<Vec<fs::DirEntry>, RuntimeError> {
    let read = fs::read_dir(path).map_err(|error| {
        let message = format!("directory `{}` could not be read: {error}", path.display());
        if is_package_root {
            root_invalid(message)
        } else {
            layout_invalid(message)
        }
    })?;
    let mut entries = Vec::new();
    for entry in read {
        entries.push(entry.map_err(|error| {
            let message = format!(
                "directory `{}` entry could not be read: {error}",
                path.display()
            );
            if is_package_root {
                root_invalid(message)
            } else {
                layout_invalid(message)
            }
        })?);
    }
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn read_bounded_text_file(path: &Path, description: &str) -> Result<String, RuntimeError> {
    let file = fs::File::open(path).map_err(|error| {
        layout_invalid(format!(
            "{description} `{}` could not be read: {error}",
            path.display()
        ))
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_DISCOVERED_TEXT_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            layout_invalid(format!(
                "{description} `{}` could not be read: {error}",
                path.display()
            ))
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_DISCOVERED_TEXT_FILE_BYTES {
        return Err(layout_invalid(format!(
            "{description} `{}` exceeds the {MAX_DISCOVERED_TEXT_FILE_BYTES} byte file limit",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|_| {
        layout_invalid(format!(
            "{description} `{}` is not valid UTF-8 text",
            path.display()
        ))
    })
}

fn root_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::PackageRootInvalid, message)
}

fn layout_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::PackageLayoutInvalid, message)
}
