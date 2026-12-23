use crate::ds::theme::Theme;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// Semantic intent for status badges and pills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeIntent {
    Ok,
    Warn,
    Media,
    Danger,
    #[allow(dead_code)]
    Accent,
    Muted,
}

fn badge_colors(intent: BadgeIntent, theme: &Theme) -> (Color, Color) {
    let p = &theme.palette;
    match intent {
        BadgeIntent::Ok => (p.ok, p.pill_ok_bg),
        BadgeIntent::Warn => (p.warn, p.pill_warn_bg),
        BadgeIntent::Media => (p.media, p.pill_media_bg),
        BadgeIntent::Danger => (p.danger, p.pill_danger_bg),
        BadgeIntent::Accent => (p.accent, p.pill_accent_bg),
        BadgeIntent::Muted => (p.text_muted, p.surface_input),
    }
}

/// Render a semantic pill badge (`" label "` on truecolor, `"[label]"` on ANSI).
pub fn badge_span(label: impl Into<String>, intent: BadgeIntent, theme: &Theme) -> Span<'static> {
    let label = label.into();
    let (fg, bg) = badge_colors(intent, theme);
    if theme.is_ansi() {
        Span::styled(
            format!("[{label}]"),
            Style::default().fg(fg).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            format!(" {label} "),
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
        )
    }
}

/// Render a semantic online/offline status dot.
pub fn status_dot(online: bool, intent: BadgeIntent, theme: &Theme) -> Span<'static> {
    let glyph = if online {
        theme.glyphs.dot_online
    } else {
        theme.glyphs.dot_offline
    };
    let (fg, _) = badge_colors(intent, theme);
    Span::styled(glyph, Style::default().fg(fg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ds::theme::ThemePreset;

    #[test]
    fn badge_renders_pill_in_truecolor_and_brackets_in_ansi() {
        let dark = Theme::from_preset(ThemePreset::NordicDark);
        let pill = badge_span("P2P", BadgeIntent::Ok, &dark);
        assert_eq!(pill.content.as_ref(), " P2P ");
        assert_eq!(pill.style.fg, Some(dark.palette.ok));
        assert_eq!(pill.style.bg, Some(dark.palette.pill_ok_bg));

        let ansi = Theme::from_preset(ThemePreset::Ansi);
        let bracket = badge_span("P2P", BadgeIntent::Ok, &ansi);
        assert_eq!(bracket.content.as_ref(), "[P2P]");
        assert_eq!(bracket.style.fg, Some(ansi.palette.ok));
    }

    #[test]
    fn status_dot_uses_expected_glyphs() {
        let dark = Theme::from_preset(ThemePreset::NordicDark);
        assert_eq!(status_dot(true, BadgeIntent::Ok, &dark).content.as_ref(), "●");
        assert_eq!(
            status_dot(false, BadgeIntent::Muted, &dark).content.as_ref(),
            "○"
        );
    }
}
