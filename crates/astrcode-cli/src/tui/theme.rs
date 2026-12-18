//! Grok-inspired visual theme system (`GrokNight` dark & `GrokDay` light).
//!
//! Emulates the high-contrast monochrome + Signal Cyan aesthetic of Grok Build:
//! transparent terminal canvas (`Color::Reset`), elevated card/code surfaces,
//! crisp rounded borders, Braille activity spinners, and semantic diff/status tones.

use ratatui::style::{Color, Modifier, Style};

/// Braille brand emblem shown in the top header and welcome banner.
pub(crate) const BRAND_EMBLEM: &str = "⣿";

/// Smooth 10-frame Braille spinner frames.
pub(crate) const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const ASSISTANT_STREAMING_LABELS: [&str; 10] = [
    "  ⠋ streaming",
    "  ⠙ streaming",
    "  ⠹ streaming",
    "  ⠸ streaming",
    "  ⠼ streaming",
    "  ⠴ streaming",
    "  ⠦ streaming",
    "  ⠧ streaming",
    "  ⠇ streaming",
    "  ⠏ streaming",
];

const TOOL_SPINNER_LABELS: [&str; 10] =
    ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];

/// Selectable visual theme presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemeKind {
    GrokNight,
    GrokDay,
}

impl ThemeKind {
    /// Detect an appropriate initial theme from standard terminal environment hints.
    pub(crate) fn detect() -> Self {
        if let Ok(colorfgbg) = std::env::var("COLORFGBG")
            && let Some(bg_str) = colorfgbg.rsplit(';').next()
            && let Ok(bg) = bg_str.trim().parse::<u8>()
            && (bg == 7 || bg == 15)
        {
            return Self::GrokDay;
        }
        Self::GrokNight
    }

    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::GrokNight => Self::GrokDay,
            Self::GrokDay => Self::GrokNight,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::GrokNight => "Grok Night (Dark)",
            Self::GrokDay => "Grok Day (Light)",
        }
    }

    pub(crate) fn palette(self) -> GrokPalette {
        match self {
            Self::GrokNight => GrokPalette::grok_night(),
            Self::GrokDay => GrokPalette::grok_day(),
        }
    }
}

/// Composer visual border mode — mirrors active interaction state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposerVisualMode {
    Idle,
    Streaming,
    Approval,
    Command,
}

/// Full color & style palette for the TUI.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GrokPalette {
    pub(crate) kind: ThemeKind,
    pub(crate) surface_bg: Color,
    pub(crate) surface_elevated_bg: Color,
    pub(crate) code_bg: Color,
    pub(crate) selection_bg: Color,
    pub(crate) diff_add_bg: Color,
    pub(crate) diff_del_bg: Color,

    pub(crate) fg_primary: Color,
    pub(crate) fg_secondary: Color,
    pub(crate) fg_muted: Color,
    pub(crate) fg_subtle: Color,

    pub(crate) border_focus: Color,

    pub(crate) accent: Color,
    pub(crate) success: Color,
    pub(crate) warning: Color,
    pub(crate) error: Color,
    pub(crate) thinking: Color,
    pub(crate) user_tint: Color,
}

impl GrokPalette {
    pub(crate) fn grok_night() -> Self {
        Self {
            kind: ThemeKind::GrokNight,
            surface_bg: Color::Rgb(20, 23, 29),
            surface_elevated_bg: Color::Rgb(28, 32, 41),
            code_bg: Color::Rgb(16, 19, 25),
            selection_bg: Color::Rgb(28, 49, 62),
            diff_add_bg: Color::Rgb(19, 44, 31),
            diff_del_bg: Color::Rgb(54, 24, 29),

            fg_primary: Color::Rgb(236, 240, 246),
            fg_secondary: Color::Rgb(186, 196, 210),
            fg_muted: Color::Rgb(126, 138, 155),
            fg_subtle: Color::Rgb(84, 94, 110),

            border_focus: Color::Rgb(56, 211, 232),

            accent: Color::Rgb(56, 211, 232),
            success: Color::Rgb(74, 214, 134),
            warning: Color::Rgb(245, 194, 78),
            error: Color::Rgb(244, 107, 114),
            thinking: Color::Rgb(169, 146, 248),
            user_tint: Color::Rgb(115, 224, 240),
        }
    }

    pub(crate) fn grok_day() -> Self {
        Self {
            kind: ThemeKind::GrokDay,
            surface_bg: Color::Rgb(244, 246, 250),
            surface_elevated_bg: Color::Rgb(233, 238, 246),
            code_bg: Color::Rgb(239, 242, 247),
            selection_bg: Color::Rgb(210, 236, 245),
            diff_add_bg: Color::Rgb(220, 246, 228),
            diff_del_bg: Color::Rgb(252, 226, 228),

            fg_primary: Color::Rgb(22, 27, 36),
            fg_secondary: Color::Rgb(62, 72, 88),
            fg_muted: Color::Rgb(106, 118, 136),
            fg_subtle: Color::Rgb(148, 160, 178),

            border_focus: Color::Rgb(0, 136, 172),

            accent: Color::Rgb(0, 136, 172),
            success: Color::Rgb(22, 148, 78),
            warning: Color::Rgb(186, 122, 10),
            error: Color::Rgb(204, 48, 60),
            thinking: Color::Rgb(108, 72, 206),
            user_tint: Color::Rgb(0, 118, 152),
        }
    }

    pub(crate) fn spinner_index(&self, tick: u64) -> usize {
        usize::try_from(tick % (SPINNER_FRAMES.len() as u64)).unwrap_or(0)
    }

    pub(crate) fn spinner_frame(&self, tick: u64) -> &'static str {
        SPINNER_FRAMES[self.spinner_index(tick)]
    }

    pub(crate) fn assistant_streaming_label(&self, tick: u64) -> &'static str {
        ASSISTANT_STREAMING_LABELS[self.spinner_index(tick)]
    }

    pub(crate) fn tool_spinner_label(&self, tick: u64) -> &'static str {
        TOOL_SPINNER_LABELS[self.spinner_index(tick)]
    }

    pub(crate) fn primary(&self) -> Style {
        Style::default().fg(self.fg_primary)
    }

    pub(crate) fn secondary(&self) -> Style {
        Style::default().fg(self.fg_secondary)
    }

    pub(crate) fn muted(&self) -> Style {
        Style::default().fg(self.fg_muted)
    }

    pub(crate) fn subtle(&self) -> Style {
        Style::default().fg(self.fg_subtle)
    }

    pub(crate) fn accent(&self) -> Style {
        Style::default().fg(self.accent)
    }

    pub(crate) fn accent_bold(&self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn success(&self) -> Style {
        Style::default().fg(self.success)
    }

    pub(crate) fn warning(&self) -> Style {
        Style::default().fg(self.warning)
    }

    pub(crate) fn error(&self) -> Style {
        Style::default().fg(self.error)
    }

    pub(crate) fn thinking(&self) -> Style {
        Style::default().fg(self.thinking)
    }

    pub(crate) fn header_bar(&self) -> Style {
        Style::default().fg(self.fg_primary).bg(self.surface_bg)
    }

    pub(crate) fn footer_bar(&self) -> Style {
        Style::default().fg(self.fg_muted).bg(self.surface_bg)
    }

    pub(crate) fn modal_surface(&self) -> Style {
        Style::default()
            .fg(self.fg_primary)
            .bg(self.surface_elevated_bg)
    }

    pub(crate) fn selected_row(&self) -> Style {
        Style::default()
            .fg(self.fg_primary)
            .bg(self.selection_bg)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn inline_code(&self) -> Style {
        Style::default().fg(self.accent).bg(self.code_bg)
    }

    pub(crate) fn code_block_line(&self) -> Style {
        Style::default().fg(self.fg_primary).bg(self.code_bg)
    }

    pub(crate) fn code_block_header(&self) -> Style {
        Style::default()
            .fg(self.fg_muted)
            .bg(self.surface_bg)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn diff_add(&self) -> Style {
        Style::default().fg(self.success).bg(self.diff_add_bg)
    }

    pub(crate) fn diff_del(&self) -> Style {
        Style::default().fg(self.error).bg(self.diff_del_bg)
    }

    pub(crate) fn diff_hunk(&self) -> Style {
        Style::default()
            .fg(self.accent)
            .bg(self.code_bg)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn pill_accent(&self) -> Style {
        Style::default()
            .fg(match self.kind {
                ThemeKind::GrokNight => Color::Rgb(12, 16, 22),
                ThemeKind::GrokDay => Color::Rgb(255, 255, 255),
            })
            .bg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn keycap(&self) -> Style {
        Style::default()
            .fg(self.fg_primary)
            .bg(self.surface_elevated_bg)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn composer_border_style(&self, mode: ComposerVisualMode) -> Style {
        match mode {
            ComposerVisualMode::Idle => Style::default().fg(self.border_focus),
            ComposerVisualMode::Streaming => Style::default().fg(self.warning),
            ComposerVisualMode::Approval => Style::default().fg(self.error),
            ComposerVisualMode::Command => Style::default().fg(self.thinking),
        }
    }

    /// Color for context utilization meter based on percentage (0..=100).
    pub(crate) fn context_meter_style(&self, percent: u8) -> Style {
        if percent >= 85 {
            self.error().add_modifier(Modifier::BOLD)
        } else if percent >= 65 {
            self.warning()
        } else {
            self.accent()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_toggle_round_trips() {
        assert_eq!(ThemeKind::GrokNight.toggle(), ThemeKind::GrokDay);
        assert_eq!(ThemeKind::GrokDay.toggle(), ThemeKind::GrokNight);
    }

    #[test]
    fn spinner_frames_cycle_cleanly() {
        let palette = ThemeKind::GrokNight.palette();
        assert_eq!(palette.spinner_frame(0), SPINNER_FRAMES[0]);
        assert_eq!(
            palette.spinner_frame(SPINNER_FRAMES.len() as u64),
            SPINNER_FRAMES[0]
        );
    }

    #[test]
    fn context_meter_escalates_color_with_usage() {
        let palette = ThemeKind::GrokNight.palette();
        assert_eq!(palette.context_meter_style(30).fg, Some(palette.accent));
        assert_eq!(palette.context_meter_style(70).fg, Some(palette.warning));
        assert_eq!(palette.context_meter_style(92).fg, Some(palette.error));
    }
}
