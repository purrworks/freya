//! Lua entry source descriptions and package module roots.
//!
//! This pure Lua host crate owns no manifest parser or directory package server;
//! the `manifest/v1` parser and repository package discovery live in
//! `freya-runtime`. This module describes where an entry chunk comes from and,
//! for App Managed package-local `require`, which canonical directory bounds
//! its modules.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use mlua::chunk::ChunkMode;
use mlua::{Lua, LuaOptions, StdLib};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::classify_mlua_error;

/// Maximum bytes read from one file-backed package entry source.
///
/// A file entry is bounded before reading so a pathologically large entry
/// cannot be loaded into host memory before the realm budgets apply. The bound
/// matches the default per-file bound of the runtime package store, so a
/// discovered or installed package entry is never larger than this limit.
const MAX_ENTRY_SOURCE_BYTES: u64 = 1024 * 1024;

/// Where a package entry chunk comes from.
///
/// A [`PackageSource::File`] source without an explicit module root uses the
/// canonical directory containing its entry file as the package module root,
/// so an entry such as `pkg/init.lua` can `require("lib.util")` from
/// `pkg/lib/util.lua`. An [`PackageSource::Inline`] source has no derived
/// location; configure [`PackageSource::with_module_root`] explicitly to allow
/// package-local `require`, otherwise module loading fails closed with
/// [`LuaHostErrorCode::ModuleInvalid`]. A file source is read with a bounded
/// source size; an oversized entry file fails closed with
/// [`LuaHostErrorCode::PackageInvalid`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageSource {
    /// Lua text held by the host, with a chunk name used in diagnostics.
    Inline {
        /// The entry chunk.
        source: String,
        /// The chunk name reported in a traceback.
        chunk_name: String,
        /// An explicit host-selected package module root for `require`.
        ///
        /// `None` means package-local module loading is unavailable for this
        /// inline source.
        module_root: Option<PathBuf>,
    },
    /// A local Lua file read when the package loads.
    File {
        /// The entry file.
        path: PathBuf,
        /// An explicit host-selected package module root for `require`.
        ///
        /// `None` derives the canonical module root from the directory
        /// containing the entry file.
        module_root: Option<PathBuf>,
    },
}

impl PackageSource {
    /// Creates an inline source with a stable chunk name.
    ///
    /// The created source has no module root; use [`Self::with_module_root`] to
    /// enable package-local `require` for inline packages.
    pub fn inline(source: impl Into<String>, chunk_name: impl Into<String>) -> Self {
        Self::Inline {
            source: source.into(),
            chunk_name: chunk_name.into(),
            module_root: None,
        }
    }

    /// Creates a source that reads `path` at load time.
    ///
    /// The module root is derived from the canonical directory containing
    /// `path` unless [`Self::with_module_root`] configures one explicitly.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::File {
            path: path.into(),
            module_root: None,
        }
    }

    /// Configures an explicit package module root for host-controlled
    /// `require`.
    ///
    /// The root is canonicalized when the entry loads. It must exist and be a
    /// directory; an unavailable or non-directory root fails the load with
    /// [`LuaHostErrorCode::ModuleInvalid`]. The explicit root replaces any
    /// root derived from a [`PackageSource::File`] location.
    pub fn with_module_root(mut self, root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        match &mut self {
            Self::Inline { module_root, .. } | Self::File { module_root, .. } => {
                *module_root = Some(root);
            }
        }
        self
    }

    /// Returns the explicit module root configured for this source, if any.
    pub fn module_root(&self) -> Option<&Path> {
        match self {
            Self::Inline { module_root, .. } | Self::File { module_root, .. } => {
                module_root.as_deref()
            }
        }
    }

    pub(crate) fn read(&self) -> Result<(String, String), LuaHostError> {
        match self {
            Self::Inline {
                source, chunk_name, ..
            } => Ok((source.clone(), chunk_name.clone())),
            Self::File { path, .. } => {
                let file = fs::File::open(path).map_err(|error| {
                    LuaHostError::new(
                        LuaHostErrorCode::Io,
                        format!("reading `{}` failed: {error}", path.display()),
                    )
                })?;
                let mut bytes = Vec::new();
                file.take(MAX_ENTRY_SOURCE_BYTES.saturating_add(1))
                    .read_to_end(&mut bytes)
                    .map_err(|error| {
                        LuaHostError::new(
                            LuaHostErrorCode::Io,
                            format!("reading `{}` failed: {error}", path.display()),
                        )
                    })?;
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_ENTRY_SOURCE_BYTES {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::PackageInvalid,
                        format!(
                            "reading `{}` failed: the entry file exceeds the {MAX_ENTRY_SOURCE_BYTES} byte limit",
                            path.display()
                        ),
                    ));
                }
                let source = String::from_utf8(bytes).map_err(|_| {
                    LuaHostError::new(
                        LuaHostErrorCode::Io,
                        format!(
                            "reading `{}` failed: the entry file is not valid UTF-8 text",
                            path.display()
                        ),
                    )
                })?;
                Ok((source, format!("@{}", path.display())))
            }
        }
    }

    /// Resolves the canonical package module root for this source.
    ///
    /// An inline source without an explicit root returns `None`; `require`
    /// then fails closed rather than consulting the process working directory.
    /// A file source without an explicit root uses the canonical directory of
    /// its entry file. The resolved root is always canonical so module target
    /// confinement compares canonical paths.
    pub(crate) fn resolve_module_root(&self) -> Result<Option<PathBuf>, LuaHostError> {
        match self {
            Self::Inline { module_root, .. } => match module_root {
                Some(root) => canonical_module_root(root).map(Some),
                None => Ok(None),
            },
            Self::File { path, module_root } => match module_root {
                Some(root) => canonical_module_root(root).map(Some),
                None => {
                    let canonical_entry =
                        fs::canonicalize(path).map_err(|_| module_root_error())?;
                    let parent = canonical_entry.parent().ok_or_else(module_root_error)?;
                    Ok(Some(parent.to_path_buf()))
                }
            },
        }
    }
}

fn canonical_module_root(root: &Path) -> Result<PathBuf, LuaHostError> {
    let canonical = fs::canonicalize(root).map_err(|_| module_root_error())?;
    let metadata = fs::metadata(&canonical).map_err(|_| module_root_error())?;
    if !metadata.is_dir() {
        return Err(module_root_error());
    }
    Ok(canonical)
}

/// Builds the stable root failure without leaking an absolute host path.
fn module_root_error() -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::ModuleInvalid,
        "the package module root is unavailable or not a directory",
    )
}

/// Compiles Lua 5.4 package source text without executing it.
///
/// This is the static syntax check package conformance tooling uses for entry
/// and module sources. The source is compiled with mlua's text-only chunk mode
/// in a fresh Lua state that loads no standard libraries, starts no Freya SDK
/// and has no module root, and the compiled chunk is dropped without running.
/// The chunk name is the safe `@package/entry` form, so syntax diagnostics
/// carry a line and message but never a host path. Bytecode signatures and NUL
/// bytes are rejected before compilation.
///
/// # Errors
///
/// Returns [`LuaHostErrorCode::PackageInvalid`] when the source is bytecode,
/// contains a NUL byte or fails to compile as Lua 5.4 text, and
/// [`LuaHostErrorCode::Internal`] when the throwaway Lua state cannot start.
pub fn validate_lua_source(source: &str) -> Result<(), LuaHostError> {
    if source.as_bytes().first() == Some(&0x1b) {
        return Err(LuaHostError::new(
            LuaHostErrorCode::PackageInvalid,
            "package source is a bytecode chunk; bytecode is not supported",
        ));
    }
    if source.contains('\0') {
        return Err(LuaHostError::new(
            LuaHostErrorCode::PackageInvalid,
            "package source contains a NUL byte and is not Lua text",
        ));
    }
    let lua = Lua::new_with(StdLib::NONE, LuaOptions::default()).map_err(|error| {
        LuaHostError::new(
            LuaHostErrorCode::Internal,
            format!("creating a Lua state for source validation failed: {error}"),
        )
    })?;
    let _chunk = lua
        .load(source)
        .set_name("@package/entry")
        .set_mode(ChunkMode::Text)
        .into_function()
        .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::PackageInvalid))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_lua_source_compiles_without_executing_and_rejects_invalid_text() {
        let source = "while true do end\nerror('source validation must not execute')\n";
        assert_eq!(validate_lua_source(source), Ok(()));

        let error = match validate_lua_source("local function broken(\n") {
            Ok(()) => panic!("broken Lua syntax must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);
        assert!(
            error.message().contains("package/entry"),
            "syntax diagnostic must carry the safe chunk name: {}",
            error.message()
        );

        for source in ["\u{1b}LuaS", "return 1\0"] {
            let error = match validate_lua_source(source) {
                Ok(()) => panic!("non-text Lua source must be rejected"),
                Err(error) => error,
            };
            assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);
        }
    }
}
