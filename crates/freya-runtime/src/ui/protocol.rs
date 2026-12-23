//! Protocol version and semantic slot vocabulary for `ui/v1`.

use std::fmt;

/// Version of the semantic UI protocol carried by a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UiProtocolVersion {
    /// Version 1, spelled `ui/v1` in manifests and diagnostics.
    V1,
}

impl UiProtocolVersion {
    /// The protocol version the runtime currently publishes.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable protocol spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "ui/v1",
        }
    }
}

impl fmt::Display for UiProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// An authorized presentation slot in the trusted Rune shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UiSlot {
    /// The main application surface.
    Main,
    /// The sidebar surface beside the main surface.
    Sidebar,
    /// An auxiliary panel region.
    Panel,
    /// The status bar region.
    Status,
}

impl UiSlot {
    /// Parses a stable lowercase slot spelling from a Lua view descriptor.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "main" => Some(Self::Main),
            "sidebar" => Some(Self::Sidebar),
            "panel" => Some(Self::Panel),
            "status" => Some(Self::Status),
            _ => None,
        }
    }

    /// Returns the stable lowercase spelling used by `freya.ui` options.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Sidebar => "sidebar",
            Self::Panel => "panel",
            Self::Status => "status",
        }
    }
}

impl fmt::Display for UiSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
