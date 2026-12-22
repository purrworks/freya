//! Reusable conformance checks for repository Lua packages.
//!
//! The harness validates the repository package layout conventions as a test
//! oracle beside the runtime `freya_runtime::package` discovery API. A
//! repository package is a
//! directory containing the closed `manifest/v1` `app.toml` manifest at its
//! root, a confined Lua entry source under the package root and optional
//! package-local `.lua` modules. Every manifest is parsed and validated with
//! the public `manifest/v1` parser, entry resolution uses package-root
//! confinement, duplicate package ids are rejected across packages and every
//! Lua source is compiled with the pure `freya-lua-host` syntax check without
//! executing package code.
//!
//! Integration test targets use the module with
//! `#[path = "support/package_conformance.rs"] mod package_conformance;` so
//! future package milestones can validate repository packages and fixtures
//! without duplicating the rules.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use freya_lua_host::validate_lua_source;
use freya_runtime::{PackageId, PackageKind, PackageManifest, ResolvedEntryPath, RuntimeErrorCode};

/// File name of the package manifest at a package root.
pub const PACKAGE_MANIFEST_FILE: &str = "app.toml";
/// Documentation file allowed at a repository package root.
pub const PACKAGE_ROOT_README: &str = "README.md";
/// Repository package roots scanned by the conformance harness.
pub const REPOSITORY_PACKAGE_ROOTS: [&str; 3] = ["bundles", "plugins", "skills"];

/// Stable classification of a package conformance failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConformanceErrorKind {
    /// A package root is missing, is not a directory or escapes its repository root.
    PackageRoot,
    /// A package or package root layout violates the repository convention.
    Layout,
    /// A package manifest is missing or fails `manifest/v1` parsing or validation.
    Manifest,
    /// The manifest entry path escapes or does not resolve inside the package root.
    EntryConfinement,
    /// A package Lua source is not valid UTF-8 Lua 5.4 text.
    LuaSource,
    /// Two packages declare the same package id.
    DuplicatePackageId,
    /// A package root scan found no package directories.
    EmptyScan,
}

/// One package conformance failure with a stable kind and diagnostic message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConformanceError {
    kind: ConformanceErrorKind,
    message: String,
}

impl ConformanceError {
    fn new(kind: ConformanceErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn kind(&self) -> ConformanceErrorKind {
        self.kind
    }

    /// Returns the human-readable diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ConformanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ConformanceError {}

/// One package directory that passed every conformance check.
#[derive(Clone, Debug)]
pub struct ConformingPackage {
    package_root: PathBuf,
    manifest: PackageManifest,
    entry: ResolvedEntryPath,
    lua_sources: Vec<PathBuf>,
}

impl ConformingPackage {
    /// Returns the canonical package root directory.
    pub fn package_root(&self) -> &Path {
        &self.package_root
    }

    /// Returns the parsed and validated package manifest.
    pub fn manifest(&self) -> &PackageManifest {
        &self.manifest
    }

    /// Returns the declared package identity.
    pub fn id(&self) -> &PackageId {
        self.manifest.id()
    }

    /// Returns the declared package role.
    pub fn kind(&self) -> PackageKind {
        self.manifest.kind()
    }

    /// Returns the confined canonical entry path.
    pub fn entry(&self) -> &ResolvedEntryPath {
        &self.entry
    }

    /// Returns every syntax-checked Lua source path in sorted order.
    pub fn lua_sources(&self) -> &[PathBuf] {
        &self.lua_sources
    }
}

/// The validated result of scanning every repository package root.
#[derive(Clone, Debug)]
pub struct RepositoryConformance {
    roots: Vec<PathBuf>,
    packages: Vec<ConformingPackage>,
}

impl RepositoryConformance {
    /// Returns the canonical repository package root directories in
    /// [`REPOSITORY_PACKAGE_ROOTS`] order.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Returns every conforming package found across the repository roots.
    pub fn packages(&self) -> &[ConformingPackage] {
        &self.packages
    }
}

/// Validates one package directory against the repository package convention.
///
/// The package root must contain a regular `app.toml` file, the manifest must
/// parse and validate as `manifest/v1`, the declared entry must resolve to a
/// `.lua` regular file confined under the canonical package root, and every
/// `.lua` source under the package root must compile as Lua 5.4 text without
/// executing. Symlinks anywhere under the package root are rejected.
///
/// # Errors
///
/// Returns a [`ConformanceError`] describing the first layout, manifest, entry
/// confinement or Lua source violation.
pub fn validate_package_directory(
    package_root: &Path,
) -> Result<ConformingPackage, ConformanceError> {
    let canonical_root =
        canonical_directory(package_root, ConformanceErrorKind::Layout, "package root")?;
    let manifest_path = canonical_root.join(PACKAGE_MANIFEST_FILE);
    let manifest_metadata = fs::symlink_metadata(&manifest_path).map_err(|error| {
        ConformanceError::new(
            ConformanceErrorKind::Layout,
            format!(
                "package `{}` must contain `{PACKAGE_MANIFEST_FILE}` at its root: {error}",
                package_root.display()
            ),
        )
    })?;
    if !manifest_metadata.file_type().is_file() {
        return Err(ConformanceError::new(
            ConformanceErrorKind::Layout,
            format!(
                "package `{}` must contain `{PACKAGE_MANIFEST_FILE}` as a regular file at its root",
                package_root.display()
            ),
        ));
    }
    let manifest = PackageManifest::parse_file(&manifest_path).map_err(|error| {
        let kind = if error.code() == RuntimeErrorCode::ManifestPathEscape {
            ConformanceErrorKind::EntryConfinement
        } else {
            ConformanceErrorKind::Manifest
        };
        ConformanceError::new(
            kind,
            format!(
                "package `{}` manifest is invalid: [{}] {}",
                package_root.display(),
                error.code(),
                error.message()
            ),
        )
    })?;
    manifest.validate().map_err(|error| {
        let kind = if error.code() == RuntimeErrorCode::ManifestPathEscape {
            ConformanceErrorKind::EntryConfinement
        } else {
            ConformanceErrorKind::Manifest
        };
        ConformanceError::new(
            kind,
            format!(
                "package `{}` manifest failed validation: [{}] {}",
                package_root.display(),
                error.code(),
                error.message()
            ),
        )
    })?;

    let entry = manifest.resolve_entry(&canonical_root).map_err(|error| {
        ConformanceError::new(
            ConformanceErrorKind::EntryConfinement,
            format!(
                "package `{}` entry `{}` is not confined: [{}] {}",
                package_root.display(),
                manifest.entry().as_str(),
                error.code(),
                error.message()
            ),
        )
    })?;
    if !entry.as_path().starts_with(&canonical_root) {
        return Err(ConformanceError::new(
            ConformanceErrorKind::EntryConfinement,
            format!(
                "package `{}` entry `{}` resolves outside the package root",
                package_root.display(),
                manifest.entry().as_str()
            ),
        ));
    }
    if entry.as_path().extension().and_then(|value| value.to_str()) != Some("lua") {
        return Err(ConformanceError::new(
            ConformanceErrorKind::Layout,
            format!(
                "package `{}` entry `{}` must name a `.lua` source file",
                package_root.display(),
                manifest.entry().as_str()
            ),
        ));
    }

    let lua_sources = collect_lua_sources(&canonical_root)?;
    if !lua_sources.iter().any(|source| source == entry.as_path()) {
        return Err(ConformanceError::new(
            ConformanceErrorKind::EntryConfinement,
            format!(
                "package `{}` entry `{}` is not a regular Lua source under the package root",
                package_root.display(),
                manifest.entry().as_str()
            ),
        ));
    }
    for source in &lua_sources {
        validate_lua_file(source)?;
    }

    Ok(ConformingPackage {
        package_root: canonical_root,
        manifest,
        entry,
        lua_sources,
    })
}

/// Scans one package root directory and validates every package directory in
/// it.
///
/// The root must exist and be a directory. Hidden entries and `README.md` are
/// ignored; every other entry must be a real package directory, so stray files
/// and symlinked directories are rejected. Package ids must be unique within
/// the scan.
///
/// # Errors
///
/// Returns [`ConformanceErrorKind::EmptyScan`] when the root has no package
/// directories, plus every layout, manifest, entry and Lua source failure of
/// [`validate_package_directory`].
pub fn scan_package_root(root: &Path) -> Result<Vec<ConformingPackage>, ConformanceError> {
    let (canonical_root, directories) = discover_package_directories(root, false, None)?;
    if directories.is_empty() {
        return Err(ConformanceError::new(
            ConformanceErrorKind::EmptyScan,
            format!(
                "package root `{}` contains no package directories",
                canonical_root.display()
            ),
        ));
    }
    let packages = validate_package_directories(&directories)?;
    ensure_unique_ids(&packages)?;
    Ok(packages)
}

/// Scans every repository package root under `repository_root`.
///
/// Each root in [`REPOSITORY_PACKAGE_ROOTS`] must exist, stay confined to the
/// canonical repository root, and contain a non-empty `README.md` plus only
/// real package directories (hidden entries are ignored). Packages found are
/// validated with [`validate_package_directory`] and package ids must be unique
/// across all roots. Empty roots are valid until packages are added there.
///
/// # Errors
///
/// Returns the first package root, layout, manifest, entry, Lua source or
/// duplicate id violation.
pub fn scan_repository_package_roots(
    repository_root: &Path,
) -> Result<RepositoryConformance, ConformanceError> {
    let canonical_repository_root = canonical_directory(
        repository_root,
        ConformanceErrorKind::PackageRoot,
        "repository root",
    )?;
    let mut roots = Vec::new();
    let mut packages = Vec::new();
    for name in REPOSITORY_PACKAGE_ROOTS {
        let root = canonical_repository_root.join(name);
        let (canonical_root, directories) =
            discover_package_directories(&root, true, Some(&canonical_repository_root))?;
        roots.push(canonical_root);
        for package in validate_package_directories(&directories)? {
            packages.push(package);
        }
    }
    ensure_unique_ids(&packages)?;
    Ok(RepositoryConformance { roots, packages })
}

fn canonical_directory(
    path: &Path,
    kind: ConformanceErrorKind,
    label: &str,
) -> Result<PathBuf, ConformanceError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        ConformanceError::new(
            kind,
            format!("{label} `{}` is unavailable: {error}", path.display()),
        )
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ConformanceError::new(
            kind,
            format!("{label} `{}` is unavailable: {error}", path.display()),
        )
    })?;
    if !metadata.is_dir() {
        return Err(ConformanceError::new(
            kind,
            format!("{label} `{}` is not a directory", path.display()),
        ));
    }
    Ok(canonical)
}

fn discover_package_directories(
    root: &Path,
    require_readme: bool,
    confine_to: Option<&Path>,
) -> Result<(PathBuf, Vec<PathBuf>), ConformanceError> {
    let canonical_root =
        canonical_directory(root, ConformanceErrorKind::PackageRoot, "package root")?;
    if let Some(repository_root) = confine_to {
        if !canonical_root.starts_with(repository_root) {
            return Err(ConformanceError::new(
                ConformanceErrorKind::PackageRoot,
                format!(
                    "package root `{}` resolves outside repository root `{}`",
                    root.display(),
                    repository_root.display()
                ),
            ));
        }
    }
    let entries = read_directory(&canonical_root, ConformanceErrorKind::PackageRoot)?;
    let mut saw_readme = false;
    let mut directories = Vec::new();
    for entry in entries {
        let path = entry.path();
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => {
                return Err(ConformanceError::new(
                    ConformanceErrorKind::Layout,
                    format!(
                        "package root `{}` contains a non-UTF-8 entry name",
                        canonical_root.display()
                    ),
                ))
            }
        };
        if name.starts_with('.') {
            continue;
        }
        let file_type = entry.file_type().map_err(|error| {
            ConformanceError::new(
                ConformanceErrorKind::Layout,
                format!(
                    "package root entry `{}` could not be inspected: {error}",
                    path.display()
                ),
            )
        })?;
        if file_type.is_symlink() {
            return Err(ConformanceError::new(
                ConformanceErrorKind::Layout,
                format!(
                    "package root `{}` contains symlink `{name}`; packages must be real directories",
                    canonical_root.display()
                ),
            ));
        }
        if file_type.is_dir() {
            directories.push(path);
            continue;
        }
        if file_type.is_file() {
            if name == PACKAGE_ROOT_README {
                let readme = fs::read_to_string(&path).map_err(|error| {
                    ConformanceError::new(
                        ConformanceErrorKind::Layout,
                        format!("`{}` could not be read: {error}", path.display()),
                    )
                })?;
                if readme.trim().is_empty() {
                    return Err(ConformanceError::new(
                        ConformanceErrorKind::Layout,
                        format!("`{}` must not be empty", path.display()),
                    ));
                }
                saw_readme = true;
                continue;
            }
            return Err(ConformanceError::new(
                ConformanceErrorKind::Layout,
                format!(
                    "package root `{}` contains unexpected file `{name}`; only `{PACKAGE_ROOT_README}` and package directories are allowed",
                    canonical_root.display()
                ),
            ));
        }
        return Err(ConformanceError::new(
            ConformanceErrorKind::Layout,
            format!(
                "package root `{}` contains unsupported entry `{name}`",
                canonical_root.display()
            ),
        ));
    }
    if require_readme && !saw_readme {
        return Err(ConformanceError::new(
            ConformanceErrorKind::Layout,
            format!(
                "package root `{}` must contain a non-empty `{PACKAGE_ROOT_README}`",
                canonical_root.display()
            ),
        ));
    }
    Ok((canonical_root, directories))
}

fn validate_package_directories(
    directories: &[PathBuf],
) -> Result<Vec<ConformingPackage>, ConformanceError> {
    let mut packages = Vec::new();
    for directory in directories {
        packages.push(validate_package_directory(directory)?);
    }
    Ok(packages)
}

fn ensure_unique_ids(packages: &[ConformingPackage]) -> Result<(), ConformanceError> {
    let mut seen: BTreeMap<&str, &Path> = BTreeMap::new();
    for package in packages {
        if let Some(existing) = seen.get(package.id().as_str()) {
            return Err(ConformanceError::new(
                ConformanceErrorKind::DuplicatePackageId,
                format!(
                    "package id `{}` is declared by both `{}` and `{}`",
                    package.id(),
                    existing.display(),
                    package.package_root().display()
                ),
            ));
        }
        let _previous = seen.insert(package.id().as_str(), package.package_root());
    }
    Ok(())
}

fn collect_lua_sources(canonical_root: &Path) -> Result<Vec<PathBuf>, ConformanceError> {
    let mut pending = vec![canonical_root.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries = read_directory(&directory, ConformanceErrorKind::Layout)?;
        for entry in entries {
            let path = entry.path();
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => {
                    return Err(ConformanceError::new(
                        ConformanceErrorKind::Layout,
                        format!(
                            "package `{}` contains a non-UTF-8 entry name",
                            canonical_root.display()
                        ),
                    ))
                }
            };
            if name.starts_with('.') {
                continue;
            }
            let file_type = entry.file_type().map_err(|error| {
                ConformanceError::new(
                    ConformanceErrorKind::Layout,
                    format!(
                        "package entry `{}` could not be inspected: {error}",
                        path.display()
                    ),
                )
            })?;
            if file_type.is_symlink() {
                return Err(ConformanceError::new(
                    ConformanceErrorKind::Layout,
                    format!(
                        "package `{}` contains symlink `{}`; package sources must stay regular files",
                        canonical_root.display(),
                        path.display()
                    ),
                ));
            }
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if file_type.is_file() {
                if path.extension().and_then(|value| value.to_str()) == Some("lua") {
                    sources.push(path);
                }
                continue;
            }
            return Err(ConformanceError::new(
                ConformanceErrorKind::Layout,
                format!(
                    "package `{}` contains unsupported entry `{}`",
                    canonical_root.display(),
                    path.display()
                ),
            ));
        }
    }
    sources.sort();
    Ok(sources)
}

fn validate_lua_file(path: &Path) -> Result<(), ConformanceError> {
    let source = fs::read_to_string(path).map_err(|error| {
        ConformanceError::new(
            ConformanceErrorKind::LuaSource,
            format!(
                "Lua source `{}` is not readable UTF-8 text: {error}",
                path.display()
            ),
        )
    })?;
    validate_lua_source(&source).map_err(|error| {
        ConformanceError::new(
            ConformanceErrorKind::LuaSource,
            format!("Lua source `{}` is invalid: {error}", path.display()),
        )
    })
}

fn read_directory(
    path: &Path,
    kind: ConformanceErrorKind,
) -> Result<Vec<fs::DirEntry>, ConformanceError> {
    let read = fs::read_dir(path).map_err(|error| {
        ConformanceError::new(
            kind,
            format!("directory `{}` could not be read: {error}", path.display()),
        )
    })?;
    let mut entries = Vec::new();
    for entry in read {
        entries.push(entry.map_err(|error| {
            ConformanceError::new(
                kind,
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
