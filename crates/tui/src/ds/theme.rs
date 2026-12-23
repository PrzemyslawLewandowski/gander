use crate::ds::chrome::ModalIntent;
use gander_core::config::ThemeName;
use ratatui::style::{Color, Modifier, Style};

/// Resolved runtime theme preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreset {
    NordicDark,
    NordicLight,
    Ansi,
    HighContrast,
}

/// Semantic color palette for TUI rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub surface_base: Color,
    pub surface_bar: Color,
    pub surface_overlay: Color,
    pub surface_input: Color,
    pub surface_selected: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub border_subtle: Color,
    pub border_focus: Color,
    pub accent: Color,
    pub ok: Color,
    pub warn: Color,
    pub media: Color,
    pub danger: Color,
    pub pill_ok_bg: Color,
    pub pill_warn_bg: Color,
    pub pill_media_bg: Color,
    pub pill_danger_bg: Color,
    pub pill_accent_bg: Color,
}

impl Palette {
    pub const NORDIC_DARK: Self = Self {
        surface_base: Color::Rgb(0x11, 0x13, 0x18),
        surface_bar: Color::Rgb(0x16, 0x19, 0x22),
        surface_overlay: Color::Rgb(0x19, 0x1D, 0x26),
        surface_input: Color::Rgb(0x22, 0x27, 0x36),
        surface_selected: Color::Rgb(0x2B, 0x35, 0x4B),
        text_primary: Color::Rgb(0xED, 0xF1, 0xF7),
        text_secondary: Color::Rgb(0xA6, 0xB0, 0xC3),
        text_muted: Color::Rgb(0x67, 0x72, 0x89),
        border_subtle: Color::Rgb(0x31, 0x38, 0x4A),
        border_focus: Color::Rgb(0x63, 0xB3, 0xED),
        accent: Color::Rgb(0x63, 0xB3, 0xED),
        ok: Color::Rgb(0x4A, 0xDE, 0x80),
        warn: Color::Rgb(0xFB, 0xBF, 0x24),
        media: Color::Rgb(0xC0, 0x84, 0xFC),
        danger: Color::Rgb(0xF8, 0x71, 0x71),
        pill_ok_bg: Color::Rgb(0x1B, 0x33, 0x29),
        pill_warn_bg: Color::Rgb(0x35, 0x2D, 0x19),
        pill_media_bg: Color::Rgb(0x2D, 0x21, 0x3B),
        pill_danger_bg: Color::Rgb(0x36, 0x1E, 0x23),
        pill_accent_bg: Color::Rgb(0x1C, 0x2E, 0x42),
    };

    pub const NORDIC_LIGHT: Self = Self {
        surface_base: Color::Rgb(0xF8, 0xF9, 0xFB),
        surface_bar: Color::Rgb(0xED, 0xF0, 0xF6),
        surface_overlay: Color::Rgb(0xFF, 0xFF, 0xFF),
        surface_input: Color::Rgb(0xEE, 0xF1, 0xF6),
        surface_selected: Color::Rgb(0xDC, 0xE8, 0xFF),
        text_primary: Color::Rgb(0x18, 0x1C, 0x24),
        text_secondary: Color::Rgb(0x4B, 0x55, 0x68),
        text_muted: Color::Rgb(0x81, 0x8B, 0xA0),
        border_subtle: Color::Rgb(0xCF, 0xD6, 0xE3),
        border_focus: Color::Rgb(0x25, 0x63, 0xEB),
        accent: Color::Rgb(0x25, 0x63, 0xEB),
        ok: Color::Rgb(0x16, 0xA3, 0x4A),
        warn: Color::Rgb(0xD9, 0x77, 0x06),
        media: Color::Rgb(0x93, 0x33, 0xEA),
        danger: Color::Rgb(0xDC, 0x26, 0x26),
        pill_ok_bg: Color::Rgb(0xE3, 0xF5, 0xEA),
        pill_warn_bg: Color::Rgb(0xFE, 0xF3, 0xDC),
        pill_media_bg: Color::Rgb(0xF3, 0xE8, 0xFF),
        pill_danger_bg: Color::Rgb(0xFE, 0xE2, 0xE2),
        pill_accent_bg: Color::Rgb(0xE0, 0xEC, 0xFF),
    };

    pub const ANSI: Self = Self {
        surface_base: Color::Reset,
        surface_bar: Color::Black,
        surface_overlay: Color::Black,
        surface_input: Color::Black,
        surface_selected: Color::DarkGray,
        text_primary: Color::White,
        text_secondary: Color::Gray,
        text_muted: Color::DarkGray,
        border_subtle: Color::DarkGray,
        border_focus: Color::Cyan,
        accent: Color::Cyan,
        ok: Color::Green,
        warn: Color::Yellow,
        media: Color::Magenta,
        danger: Color::Red,
        pill_ok_bg: Color::Reset,
        pill_warn_bg: Color::Reset,
        pill_media_bg: Color::Reset,
        pill_danger_bg: Color::Reset,
        pill_accent_bg: Color::Reset,
    };

    pub const HIGH_CONTRAST: Self = Self {
        surface_base: Color::Rgb(0x00, 0x00, 0x00),
        surface_bar: Color::Rgb(0x00, 0x00, 0x00),
        surface_overlay: Color::Rgb(0x05, 0x05, 0x05),
        surface_input: Color::Rgb(0x12, 0x12, 0x12),
        surface_selected: Color::Rgb(0x2C, 0x3D, 0x55),
        text_primary: Color::Rgb(0xFF, 0xFF, 0xFF),
        text_secondary: Color::Rgb(0xE2, 0xE8, 0xF0),
        text_muted: Color::Rgb(0xA3, 0xB1, 0xC6),
        border_subtle: Color::Rgb(0x66, 0x75, 0x8F),
        border_focus: Color::Rgb(0x00, 0xF0, 0xFF),
        accent: Color::Rgb(0x00, 0xF0, 0xFF),
        ok: Color::Rgb(0x00, 0xFF, 0x88),
        warn: Color::Rgb(0xFF, 0xE6, 0x00),
        media: Color::Rgb(0xFF, 0x66, 0xFF),
        danger: Color::Rgb(0xFF, 0x4D, 0x4D),
        pill_ok_bg: Color::Rgb(0x00, 0x3B, 0x20),
        pill_warn_bg: Color::Rgb(0x3D, 0x36, 0x00),
        pill_media_bg: Color::Rgb(0x3B, 0x00, 0x3B),
        pill_danger_bg: Color::Rgb(0x42, 0x0E, 0x0E),
        pill_accent_bg: Color::Rgb(0x00, 0x38, 0x40),
    };

    pub const fn for_preset(preset: ThemePreset) -> Self {
        match preset {
            ThemePreset::NordicDark => Self::NORDIC_DARK,
            ThemePreset::NordicLight => Self::NORDIC_LIGHT,
            ThemePreset::Ansi => Self::ANSI,
            ThemePreset::HighContrast => Self::HIGH_CONTRAST,
        }
    }
}

/// Centralized glyph tokens used across TUI controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphSet {
    pub cursor_active: &'static str,
    pub dot_online: &'static str,
    pub dot_offline: &'static str,
    pub ack_ok: &'static str,
    pub ack_pending: &'static str,
    pub rule_h: &'static str,
    pub prompt_sep: &'static str,
    pub check_on: &'static str,
    pub check_off: &'static str,
    pub cycle_l: &'static str,
    pub cycle_r: &'static str,
    pub selected_mark: &'static str,
}

impl Default for GlyphSet {
    fn default() -> Self {
        Self {
            cursor_active: "▸",
            dot_online: "●",
            dot_offline: "○",
            ack_ok: "✓",
            ack_pending: "…",
            rule_h: "─",
            prompt_sep: "›",
            check_on: "[x]",
            check_off: "[ ]",
            cycle_l: "<",
            cycle_r: ">",
            selected_mark: "✓",
        }
    }
}

/// Active theme combining resolved preset, configured name, palette, and glyphs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub preset: ThemePreset,
    pub configured: ThemeName,
    pub palette: Palette,
    pub glyphs: GlyphSet,
}

impl Theme {
    /// Resolve `ThemeName::Auto` using `COLORTERM` (`truecolor` / `24bit` -> `NordicDark`, else `Ansi`).
    pub fn resolve_auto(colorterm: Option<&str>) -> ThemePreset {
        match colorterm {
            Some(val) => {
                let lower = val.to_ascii_lowercase();
                if lower.contains("truecolor") || lower.contains("24bit") {
                    ThemePreset::NordicDark
                } else {
                    ThemePreset::Ansi
                }
            }
            None => ThemePreset::Ansi,
        }
    }

    /// Build a [`Theme`] from a persisted [`ThemeName`], reading `COLORTERM` for `Auto`.
    pub fn from_config(name: ThemeName) -> Self {
        let preset = match name {
            ThemeName::Auto => {
                let colorterm = std::env::var("COLORTERM").ok();
                Self::resolve_auto(colorterm.as_deref())
            }
            ThemeName::NordicDark => ThemePreset::NordicDark,
            ThemeName::NordicLight => ThemePreset::NordicLight,
            ThemeName::Ansi => ThemePreset::Ansi,
            ThemeName::HighContrast => ThemePreset::HighContrast,
        };
        Self {
            preset,
            configured: name,
            palette: Palette::for_preset(preset),
            glyphs: GlyphSet::default(),
        }
    }

    /// Build a [`Theme`] directly from a concrete [`ThemePreset`].
    #[allow(dead_code)]
    pub fn from_preset(preset: ThemePreset) -> Self {
        let configured = match preset {
            ThemePreset::NordicDark => ThemeName::NordicDark,
            ThemePreset::NordicLight => ThemeName::NordicLight,
            ThemePreset::Ansi => ThemeName::Ansi,
            ThemePreset::HighContrast => ThemeName::HighContrast,
        };
        Self {
            preset,
            configured,
            palette: Palette::for_preset(preset),
            glyphs: GlyphSet::default(),
        }
    }

    pub fn is_ansi(&self) -> bool {
        self.preset == ThemePreset::Ansi
    }

    pub fn base(&self) -> Style {
        Style::default()
            .fg(self.palette.text_primary)
            .bg(self.palette.surface_base)
    }

    pub fn bar(&self) -> Style {
        Style::default()
            .fg(self.palette.text_primary)
            .bg(self.palette.surface_bar)
    }

    pub fn overlay(&self) -> Style {
        Style::default()
            .fg(self.palette.text_primary)
            .bg(self.palette.surface_overlay)
    }

    pub fn input(&self) -> Style {
        Style::default()
            .fg(self.palette.text_primary)
            .bg(self.palette.surface_input)
    }

    pub fn selected_row(&self) -> Style {
        Style::default()
            .fg(self.palette.text_primary)
            .bg(self.palette.surface_selected)
            .add_modifier(Modifier::BOLD)
    }

    pub fn unselected_row(&self) -> Style {
        Style::default()
            .fg(self.palette.text_secondary)
            .bg(self.palette.surface_overlay)
    }

    pub fn text_primary(&self) -> Style {
        Style::default().fg(self.palette.text_primary)
    }

    pub fn text_secondary(&self) -> Style {
        Style::default().fg(self.palette.text_secondary)
    }

    pub fn text_muted(&self) -> Style {
        Style::default().fg(self.palette.text_muted)
    }

    pub fn keycap(&self) -> Style {
        Style::default()
            .fg(self.palette.text_primary)
            .bg(self.palette.surface_input)
            .add_modifier(Modifier::BOLD)
    }

    pub fn prompt(&self) -> Style {
        Style::default()
            .fg(self.palette.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub fn placeholder(&self) -> Style {
        Style::default().fg(self.palette.text_muted)
    }

    pub fn intent_color(&self, intent: ModalIntent) -> Color {
        match intent {
            ModalIntent::Navigation => self.palette.accent,
            ModalIntent::Media => self.palette.media,
            ModalIntent::Caution => self.palette.warn,
            ModalIntent::Danger => self.palette.danger,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_auto_detects_truecolor_and_falls_back_to_ansi() {
        assert_eq!(Theme::resolve_auto(Some("truecolor")), ThemePreset::NordicDark);
        assert_eq!(Theme::resolve_auto(Some("24bit")), ThemePreset::NordicDark);
        assert_eq!(Theme::resolve_auto(Some("TrueColor")), ThemePreset::NordicDark);
        assert_eq!(Theme::resolve_auto(Some("256color")), ThemePreset::Ansi);
        assert_eq!(Theme::resolve_auto(Some("")), ThemePreset::Ansi);
        assert_eq!(Theme::resolve_auto(None), ThemePreset::Ansi);
    }

    #[test]
    fn from_preset_populates_expected_fields() {
        let dark = Theme::from_preset(ThemePreset::NordicDark);
        assert!(!dark.is_ansi());
        assert_eq!(dark.configured, ThemeName::NordicDark);
        assert_eq!(dark.palette.accent, Color::Rgb(0x63, 0xB3, 0xED));

        let ansi = Theme::from_preset(ThemePreset::Ansi);
        assert!(ansi.is_ansi());
        assert_eq!(ansi.configured, ThemeName::Ansi);
        assert_eq!(ansi.palette.pill_ok_bg, Color::Reset);
    }
}
