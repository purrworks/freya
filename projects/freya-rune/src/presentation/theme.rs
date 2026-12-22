//! Closed mappings from `ui/v1` semantic style tokens to Rune design tokens.
//!
//! Every color, spacing, radius and type value comes from `rune::tok` or the
//! appearance theme it builds. There are no literal colors, CSS strings, URLs or
//! filesystem paths in this mapping: each closed `ui/v1` token selects one
//! closed Rune token.

use freya_runtime::{UiSpacing, UiStyle, UiTone, UiVariant};
use rune::{tok, Color};

use super::UiAppearance;

/// Stroke width used for semantic borders and dividers, in logical points.
pub(crate) const BORDER_WIDTH: f32 = 1.0;

/// Visible size of a checkbox indicator, in logical points.
pub(crate) const CHECKBOX_SIZE: f32 = 16.0;

/// The closed Rune token palette for one appearance.
pub(crate) struct PresentationTheme {
    dark: bool,
    tokens: tok::Theme,
}

/// Closed surface, border and foreground colors for one control.
pub(crate) struct SurfacePalette {
    pub(crate) fill: Option<Color>,
    pub(crate) border: Option<Color>,
    pub(crate) text: Color,
}

impl PresentationTheme {
    pub(crate) fn new(appearance: UiAppearance) -> Self {
        let dark = appearance == UiAppearance::Dark;
        Self {
            dark,
            tokens: tok::theme(dark),
        }
    }

    /// Returns the window and content background color for the appearance.
    pub(crate) fn background(&self) -> Color {
        self.tokens.bg
    }

    /// Maps a semantic spacing token to a Rune space token in logical points.
    pub(crate) fn spacing(spacing: UiSpacing) -> f32 {
        match spacing {
            UiSpacing::Small => tok::space::S1,
            UiSpacing::Medium => tok::space::S2,
            UiSpacing::Large => tok::space::S3,
        }
    }

    /// Maps a semantic tone token to a Rune theme or accent color.
    pub(crate) fn accent_color(&self, tone: UiTone) -> Color {
        match tone {
            UiTone::Neutral => self.tokens.text,
            UiTone::Muted => self.tokens.text_secondary,
            UiTone::Accent => tok::accent(0, self.dark),
            UiTone::Success => tok::accent(4, self.dark),
            UiTone::Warning => tok::accent(3, self.dark),
            UiTone::Danger => tok::accent(2, self.dark),
        }
    }

    /// Returns the text foreground color for a node's optional tone token.
    pub(crate) fn text_color(&self, style: UiStyle) -> Color {
        match style.tone {
            Some(tone) => self.accent_color(tone),
            None => self.tokens.text,
        }
    }

    /// Returns the subdued text color used for placeholder content.
    pub(crate) fn muted_text_color(&self) -> Color {
        self.tokens.text_secondary
    }

    /// Returns the default control text color.
    pub(crate) fn control_text_color(&self) -> Color {
        self.tokens.text
    }

    /// Returns the card surface color.
    pub(crate) fn card(&self) -> Color {
        self.tokens.card
    }

    /// Returns the subtle card border color.
    pub(crate) fn card_border(&self) -> Color {
        self.tokens.card_border
    }

    /// Returns the accent color for a node, defaulting to the first accent slot.
    pub(crate) fn accent(&self, tone: Option<UiTone>) -> Color {
        match tone {
            Some(tone) => self.accent_color(tone),
            None => tok::accent(0, self.dark),
        }
    }

    /// Returns the foreground color that contrasts with an accent fill.
    pub(crate) fn on_accent(&self) -> Color {
        self.tokens.bg
    }

    /// Returns the divider line color for a node's optional tone token.
    pub(crate) fn divider_color(&self, style: UiStyle) -> Color {
        match style.tone {
            Some(tone) => self.accent_color(tone),
            None => self.tokens.separator,
        }
    }

    /// Maps a button's semantic tone and variant tokens to its closed palette.
    pub(crate) fn button_palette(&self, style: UiStyle) -> SurfacePalette {
        let tone_text = self.text_color(style);
        match style.variant.unwrap_or(UiVariant::Secondary) {
            UiVariant::Primary => SurfacePalette {
                fill: Some(self.accent(style.tone)),
                border: None,
                text: self.on_accent(),
            },
            UiVariant::Secondary => SurfacePalette {
                fill: Some(self.card()),
                border: Some(match style.tone {
                    Some(tone) => self.accent_color(tone),
                    None => self.card_border(),
                }),
                text: tone_text,
            },
            UiVariant::Ghost => SurfacePalette {
                fill: None,
                border: None,
                text: tone_text,
            },
        }
    }

    /// Maps a text input or select's semantic tone and variant tokens to its closed palette.
    pub(crate) fn field_palette(&self, style: UiStyle) -> SurfacePalette {
        let border = match style.tone {
            Some(tone) => self.accent_color(tone),
            None => self.card_border(),
        };
        match style.variant.unwrap_or(UiVariant::Secondary) {
            UiVariant::Primary => SurfacePalette {
                fill: Some(self.card()),
                border: Some(self.accent(style.tone)),
                text: self.control_text_color(),
            },
            UiVariant::Secondary => SurfacePalette {
                fill: Some(self.card()),
                border: Some(border),
                text: self.control_text_color(),
            },
            UiVariant::Ghost => SurfacePalette {
                fill: None,
                border: None,
                text: self.control_text_color(),
            },
        }
    }

    /// Returns the unchecked or checked checkbox indicator `(fill, border)` colors.
    pub(crate) fn checkbox_indicator(&self, style: UiStyle, checked: bool) -> (Color, Color) {
        let accent = self.accent(style.tone);
        if checked {
            (accent, accent)
        } else {
            let border = match style.tone {
                Some(tone) => self.accent_color(tone),
                None => self.card_border(),
            };
            (self.card(), border)
        }
    }
}
