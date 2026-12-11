//! Lua package identity and source descriptions.
//!
//! A manifest parser and a directory package server are later milestones. This
//! module deliberately accepts a package built in Rust: a runtime name, a
//! version, one entry source and the service names it provides or requires.

use std::path::PathBuf;

use freya_kernel::{KernelName, PluginVersion};

use crate::error::{LuaHostError, LuaHostErrorCode};

/// Where a package entry chunk comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageSource {
    /// Lua text held by the host, with a chunk name used in diagnostics.
    Inline {
        /// The entry chunk.
        source: String,
        /// The chunk name reported in a traceback.
        chunk_name: String,
    },
    /// A local Lua file read when the package loads.
    File {
        /// The entry file.
        path: PathBuf,
    },
}

impl PackageSource {
    /// Creates an inline source with a stable chunk name.
    pub fn inline(source: impl Into<String>, chunk_name: impl Into<String>) -> Self {
        Self::Inline {
            source: source.into(),
            chunk_name: chunk_name.into(),
        }
    }

    /// Creates a source that reads `path` at load time.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::File { path: path.into() }
    }

    pub(crate) fn read(&self) -> Result<(String, String), LuaHostError> {
        match self {
            Self::Inline { source, chunk_name } => Ok((source.clone(), chunk_name.clone())),
            Self::File { path } => {
                let source = std::fs::read_to_string(path).map_err(|error| {
                    LuaHostError::new(
                        LuaHostErrorCode::Io,
                        format!("reading `{}` failed: {error}", path.display()),
                    )
                })?;
                Ok((source, format!("@{}", path.display())))
            }
        }
    }
}

/// One Lua package the host can mount as a kernel plugin.
#[derive(Clone, Debug)]
pub struct LuaPackage {
    id: KernelName,
    version: PluginVersion,
    source: PackageSource,
    provides: Vec<KernelName>,
    requires: Vec<KernelName>,
}

impl LuaPackage {
    /// Creates a package with an empty inline entry.
    ///
    /// A package without an entry cannot load; set one with
    /// [`LuaPackage::with_source`].
    pub fn new(id: impl Into<KernelName>, version: impl Into<PluginVersion>) -> Self {
        let id = id.into();
        let chunk_name = format!("@{}", id.as_str());
        Self {
            id,
            version: version.into(),
            source: PackageSource::inline("", chunk_name),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    /// Sets the entry source.
    pub fn with_source(mut self, source: PackageSource) -> Self {
        self.source = source;
        self
    }

    /// Declares one service this package provides.
    pub fn provide(mut self, name: impl Into<KernelName>) -> Self {
        self.provides.push(name.into());
        self
    }

    /// Declares one service this package requires before activation.
    pub fn require(mut self, name: impl Into<KernelName>) -> Self {
        self.requires.push(name.into());
        self
    }

    /// Returns the package identity.
    pub fn id(&self) -> &KernelName {
        &self.id
    }

    /// Returns the package version.
    pub fn version(&self) -> &PluginVersion {
        &self.version
    }

    /// Returns the entry source.
    pub fn source(&self) -> &PackageSource {
        &self.source
    }

    /// Returns the service names this package provides.
    pub fn provides(&self) -> &[KernelName] {
        &self.provides
    }

    /// Returns the service names this package requires.
    pub fn requires(&self) -> &[KernelName] {
        &self.requires
    }

    /// Rejects a package that cannot be mounted.
    pub fn validate(&self) -> Result<(), LuaHostError> {
        if self.id.as_str().is_empty() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::PackageInvalid,
                "a Lua package id must not be empty",
            ));
        }
        Ok(())
    }
}
