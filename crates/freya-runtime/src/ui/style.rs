//! Closed semantic style tokens for `ui/v1`.
//!
//! Style values are semantic roles rather than raw presentation values: there
//! are no colors, CSS strings, URLs or arbitrary numeric values. The Rune
//! adapter maps the closed tokens to its theme and layout vocabulary.

use std::fmt;

/// Semantic spacing token used for `gap` and `padding`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiSpacing {
    /// Compact spacing.
    Small,
    /// Default spacing.
    Medium,
    /// Generous spacing.
    Large,
}

impl UiSpacing {
    /// Returns the stable lowercase token spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }
}

impl fmt::Display for UiSpacing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Alignment token along a container's cross axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiAlign {
    /// Align to the start edge.
    Start,
    /// Center on the cross axis.
    Center,
    /// Align to the end edge.
    End,
    /// Stretch to fill the cross axis.
    Stretch,
}

impl UiAlign {
    /// Returns the stable lowercase token spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Center => "center",
            Self::End => "end",
            Self::Stretch => "stretch",
        }
    }
}

impl fmt::Display for UiAlign {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Distribution token along a container's main axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiJustify {
    /// Pack children at the start edge.
    Start,
    /// Center children on the main axis.
    Center,
    /// Pack children at the end edge.
    End,
    /// Distribute children evenly with space between them.
    SpaceBetween,
}

impl UiJustify {
    /// Returns the stable lowercase token spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Center => "center",
            Self::End => "end",
            Self::SpaceBetween => "space_between",
        }
    }
}

impl fmt::Display for UiJustify {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Semantic color role token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiTone {
    /// The frontend's default foreground and background role.
    Neutral,
    /// Subdued content with lower emphasis.
    Muted,
    /// The application accent role.
    Accent,
    /// A successful or positive state role.
    Success,
    /// A warning state role.
    Warning,
    /// A destructive or error state role.
    Danger,
}

impl UiTone {
    /// Returns the stable lowercase token spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Muted => "muted",
            Self::Accent => "accent",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Danger => "danger",
        }
    }
}

impl fmt::Display for UiTone {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Visual emphasis role token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiVariant {
    /// The primary action emphasis.
    Primary,
    /// Secondary emphasis.
    Secondary,
    /// Minimal emphasis without a filled surface.
    Ghost,
}

impl UiVariant {
    /// Returns the stable lowercase token spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Ghost => "ghost",
        }
    }
}

impl fmt::Display for UiVariant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Image fitting token inside an image node's laid-out box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiImageFit {
    /// Scale uniformly so the whole image is visible, letterboxing spare space.
    Fit,
    /// Scale uniformly so the box is covered, cropping any overflow.
    Fill,
    /// Scale each axis independently to fill the box.
    Stretch,
}

impl UiImageFit {
    /// Returns the stable lowercase token spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fit => "fit",
            Self::Fill => "fill",
            Self::Stretch => "stretch",
        }
    }
}

impl fmt::Display for UiImageFit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Closed semantic style tokens applied to one node.
///
/// Every field is optional; an omitted token leaves the frontend's default
/// presentation for that node type in effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct UiStyle {
    /// Space between a container's children.
    pub gap: Option<UiSpacing>,
    /// Space between a node's content and its boundary.
    pub padding: Option<UiSpacing>,
    /// Alignment along a container's cross axis.
    pub align: Option<UiAlign>,
    /// Distribution along a container's main axis.
    pub justify: Option<UiJustify>,
    /// Semantic color role.
    pub tone: Option<UiTone>,
    /// Visual emphasis role.
    pub variant: Option<UiVariant>,
    /// Image fitting mode; used by `image` nodes and ignored elsewhere.
    pub fit: Option<UiImageFit>,
}
