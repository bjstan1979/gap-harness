use crate::agent::edit::atomic_write_checked;
use anyhow::{Context, Result};
use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use std::{fs, io::ErrorKind, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeId {
    #[default]
    #[serde(alias = "catppuccin-latte")]
    System,
    TokyoNight,
    #[serde(alias = "catppuccin-mocha")]
    Vesper,
    GruvboxDark,
}

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    // Surfaces
    pub bg: Color,
    pub overlay_bg: Color,
    pub selection_bg: Color,
    pub selection_fg: Color,
    pub active_bg: Color,
    pub active_fg: Color,

    // Text hierarchy
    pub text: Color,
    pub text_bright: Color,
    pub text_secondary: Color,
    pub muted: Color,
    pub border: Color,
    pub input_hint: Color,
    pub input_border: Color,

    // Brand & semantic accents
    pub accent: Color,
    pub accent_alt: Color,
    pub info: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,

    // Pills & badges
    pub pill_bg: Color,
    pub pill_fg: Color,
    pub pill_muted: Color,
    pub toast_bg: Color,
    pub toast_fg: Color,
    pub scroll_badge_bg: Color,
    pub scroll_badge_fg: Color,

    // Markdown & code highlighting
    pub md_h1: Color,
    pub md_h2: Color,
    pub md_h3: Color,
    pub md_code_fg: Color,
    pub md_math: Color,
    pub md_syntax: Color,
    pub code_keyword: Color,
    pub code_type: Color,
    pub code_string: Color,
}

// Custom sRGB palettes for the TUI, not copies of Apple's dynamic system colors.
// Following Apple HIG Color, separate surface and label hierarchy from accent and status.
const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

struct DarkColors {
    canvas: Color,
    panel: Color,
    control: Color,
    focused: Color,
    selected: Color,
    text: Color,
    emphasis: Color,
    secondary: Color,
    muted: Color,
    separator: Color,
    input_outline: Color,
    accent: Color,
    // Semantic colors carry each theme's temperature instead of one shared set.
    success: Color,
    warning: Color,
    error: Color,
    info: Color,
}

impl DarkColors {
    fn palette(self) -> ThemePalette {
        let success = self.success;
        ThemePalette {
            bg: self.canvas,
            overlay_bg: self.panel,
            selection_bg: self.selected,
            selection_fg: self.emphasis,
            active_bg: self.focused,
            active_fg: self.emphasis,

            text: self.text,
            text_bright: self.emphasis,
            text_secondary: self.secondary,
            muted: self.muted,
            border: self.separator,
            input_hint: self.muted,
            input_border: self.input_outline,

            accent: self.accent,
            accent_alt: self.secondary,
            info: self.info,
            success,
            warning: self.warning,
            error: self.error,

            pill_bg: self.control,
            pill_fg: self.text,
            pill_muted: self.secondary,
            toast_bg: self.control,
            toast_fg: success,
            scroll_badge_bg: self.control,
            scroll_badge_fg: self.text,

            md_h1: self.emphasis,
            md_h2: self.text,
            md_h3: self.secondary,
            md_code_fg: self.emphasis,
            md_math: self.emphasis,
            md_syntax: self.muted,
            code_keyword: rgb(0xC8B4EF),
            code_type: rgb(0xA2C6E1),
            code_string: rgb(0xB2C99C),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedTheme {
    theme: ThemeId,
}

impl ThemeId {
    pub const ALL: [ThemeId; 4] = [
        ThemeId::System,
        ThemeId::TokyoNight,
        ThemeId::Vesper,
        ThemeId::GruvboxDark,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::TokyoNight => "tokyo-night",
            Self::Vesper => "vesper",
            Self::GruvboxDark => "gruvbox-dark",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::System => "System Default",
            Self::TokyoNight => "Tokyo Night",
            Self::Vesper => "Vesper",
            Self::GruvboxDark => "Gruvbox Dark",
        }
    }

    pub fn mode_label(self) -> &'static str {
        match self {
            Self::System => "auto",
            Self::Vesper => "soft",
            _ => "dark",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::System => "Follows terminal default palette & background",
            Self::TokyoNight => "Blue slate · clear blue focus",
            Self::Vesper => "Soft graphite · muted teal focus",
            Self::GruvboxDark => "Warm charcoal · muted mauve focus",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        match norm.as_str() {
            "system" | "system-default" | "default" | "auto" | "terminal" | "native" => {
                Some(Self::System)
            }
            "tokyo-night" | "tokyonight" | "tokyo" | "night" => Some(Self::TokyoNight),
            "vesper" | "oled" | "black" | "noir" => Some(Self::Vesper),
            "gruvbox-dark" | "gruvbox" | "warm" => Some(Self::GruvboxDark),
            _ => None,
        }
    }

    /// Five representative swatch colors shown in the `/theme` selector.
    pub fn swatches(self) -> [Color; 5] {
        let p = self.palette();
        let bg_swatch = if p.bg == Color::Reset {
            Color::DarkGray
        } else {
            p.bg
        };
        [bg_swatch, p.accent, p.accent_alt, p.success, p.warning]
    }

    pub fn palette(self) -> ThemePalette {
        match self {
            // Native terminal theme: preserves terminal background & ANSI palette
            Self::System => ThemePalette {
                bg: Color::Reset,
                overlay_bg: Color::Reset,
                selection_bg: Color::Rgb(54, 83, 115),
                selection_fg: Color::Rgb(224, 234, 243),
                active_bg: Color::Rgb(48, 70, 94),
                active_fg: Color::Rgb(211, 229, 243),

                text: Color::Reset,
                text_bright: Color::Reset,
                text_secondary: Color::Reset,
                muted: Color::DarkGray,
                border: Color::DarkGray,
                input_hint: Color::DarkGray,
                input_border: Color::DarkGray,

                accent: Color::Cyan,
                accent_alt: Color::Magenta,
                info: Color::LightBlue,
                success: Color::Green,
                warning: Color::Yellow,
                error: Color::LightRed,

                pill_bg: Color::Rgb(41, 54, 68),
                pill_fg: Color::Rgb(179, 213, 237),
                pill_muted: Color::Rgb(170, 184, 200),
                toast_bg: Color::Rgb(37, 63, 57),
                toast_fg: Color::Rgb(176, 218, 202),
                scroll_badge_bg: Color::Rgb(65, 56, 44),
                scroll_badge_fg: Color::Rgb(227, 201, 153),

                md_h1: Color::Cyan,
                md_h2: Color::Magenta,
                md_h3: Color::Reset,
                md_code_fg: Color::Cyan,
                md_math: Color::Cyan,
                md_syntax: Color::DarkGray,
                code_keyword: Color::Magenta,
                code_type: Color::Cyan,
                code_string: Color::Green,
            },
            Self::TokyoNight => DarkColors {
                canvas: rgb(0x171B24),
                panel: rgb(0x222832),
                control: rgb(0x2B3442),
                focused: rgb(0x243B57),
                selected: rgb(0x2A4D73),
                text: rgb(0xD5DAE3),
                emphasis: rgb(0xEEF1F6),
                secondary: rgb(0xB2BBC9),
                muted: rgb(0x9CA8B8),
                separator: rgb(0x4B5565),
                input_outline: rgb(0x606F85),
                accent: rgb(0x7EB3FF),
                success: rgb(0x7FD8A4),
                warning: rgb(0xE8C07A),
                error: rgb(0xFF8FA3),
                info: rgb(0x8CCCF6),
            }
            .palette(),
            Self::Vesper => DarkColors {
                canvas: rgb(0x202225),
                panel: rgb(0x27292C),
                control: rgb(0x2E3134),
                focused: rgb(0x263637),
                selected: rgb(0x304345),
                text: rgb(0xB3B6BA),
                emphasis: rgb(0xC3C6CB),
                secondary: rgb(0xA7AAAE),
                muted: rgb(0x9BA0A4),
                separator: rgb(0x494D51),
                input_outline: rgb(0x6B7077),
                accent: rgb(0x7DBCB8),
                success: rgb(0x8FC7A8),
                warning: rgb(0xD9B98A),
                error: rgb(0xE59AA4),
                info: rgb(0x9FC3D9),
            }
            .palette(),
            Self::GruvboxDark => DarkColors {
                canvas: rgb(0x24221F),
                panel: rgb(0x2F2C28),
                control: rgb(0x3A3530),
                focused: rgb(0x493647),
                selected: rgb(0x66495D),
                text: rgb(0xE0D9D0),
                emphasis: rgb(0xF5EEE5),
                secondary: rgb(0xBFB6AA),
                muted: rgb(0xB2A89E),
                separator: rgb(0x544D45),
                input_outline: rgb(0x757065),
                accent: rgb(0xE4ADD0),
                success: rgb(0xB8D98A),
                warning: rgb(0xF2C879),
                error: rgb(0xFF9E8A),
                info: rgb(0xA8C8D8),
            }
            .palette(),
        }
    }

    fn path() -> Result<PathBuf> {
        Ok(crate::agent::home_dir()
            .context("Home directory unavailable")?
            .join(".gap-harness")
            .join("theme.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        let saved: SavedTheme = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid theme config in {}", path.display()))?;
        Ok(saved.theme)
    }

    pub fn save(self) -> Result<()> {
        let path = Self::path()?;
        let payload = serde_json::to_vec_pretty(&SavedTheme { theme: self })?;
        atomic_write_checked(&path, &payload, || Ok(()))
            .with_context(|| format!("Cannot save theme to {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("expected a fixed RGB color, got {color:?}");
        };
        let linear = |channel: u8| {
            let c = f64::from(channel) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast(fg: Color, bg: Color) -> f64 {
        let (a, b) = (luminance(fg), luminance(bg));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn vesper_avoids_high_glare_text() {
        let t = ThemeId::Vesper.palette();
        let prose = contrast(t.text, t.bg);
        let emphasis = contrast(t.text_bright, t.bg);
        assert!(prose <= 8.5, "Vesper prose contrast: {prose:.2}");
        assert!(emphasis <= 10.0, "Vesper emphasis contrast: {emphasis:.2}");
    }
    #[test]
    fn reading_and_control_colors_keep_contrast() {
        for theme in ThemeId::ALL {
            let t = theme.palette();
            let check = |fg, bg, minimum| {
                let ratio = contrast(fg, bg);
                assert!(ratio >= minimum, "{theme:?} {fg:?} on {bg:?}: {ratio:.2}");
            };
            for (fg, bg) in [
                (t.active_fg, t.active_bg),
                (t.selection_fg, t.selection_bg),
                (t.pill_fg, t.pill_bg),
                (t.pill_muted, t.pill_bg),
                (t.toast_fg, t.toast_bg),
                (t.scroll_badge_fg, t.scroll_badge_bg),
            ] {
                check(fg, bg, 4.5);
            }
            // The terminal chooses the native foreground, background and ANSI colors.
            if theme == ThemeId::System {
                continue;
            }
            // Small terminal labels use the 4.5:1 target; keep prose stronger at 7:1.
            for bg in [t.bg, t.overlay_bg] {
                check(t.text, bg, 7.0);
                for fg in [
                    t.text_bright,
                    t.text_secondary,
                    t.muted,
                    t.input_hint,
                    t.accent,
                    t.accent_alt,
                    t.info,
                    t.success,
                    t.warning,
                    t.error,
                    t.md_h1,
                    t.md_h2,
                    t.md_h3,
                    t.md_code_fg,
                    t.md_math,
                    t.md_syntax,
                    t.code_keyword,
                    t.code_type,
                    t.code_string,
                ] {
                    check(fg, bg, 4.5);
                }
            }
            for bg in [t.active_bg, t.pill_bg] {
                for fg in [
                    t.accent,
                    t.accent_alt,
                    t.muted,
                    t.text_secondary,
                    t.success,
                    t.warning,
                    t.error,
                ] {
                    check(fg, bg, 4.5);
                }
            }
            check(t.input_border, t.bg, 3.0);
            assert!(luminance(t.bg) < luminance(t.overlay_bg), "{theme:?}");
            assert!(
                luminance(t.overlay_bg) < luminance(t.active_bg),
                "{theme:?}"
            );
        }
    }

    #[test]
    fn parses_canonical_slugs_and_aliases() {
        assert_eq!(ThemeId::parse("system"), Some(ThemeId::System));
        assert_eq!(ThemeId::parse("default"), Some(ThemeId::System));
        assert_eq!(ThemeId::parse("tokyo-night"), Some(ThemeId::TokyoNight));
        assert_eq!(ThemeId::parse("tokyo"), Some(ThemeId::TokyoNight));
        assert_eq!(ThemeId::parse("vesper"), Some(ThemeId::Vesper));
        assert_eq!(ThemeId::parse("oled"), Some(ThemeId::Vesper));
        assert_eq!(ThemeId::parse("gruvbox-dark"), Some(ThemeId::GruvboxDark));
        assert_eq!(ThemeId::parse("gruvbox"), Some(ThemeId::GruvboxDark));
        assert_eq!(ThemeId::parse("unknown"), None);
    }

    #[test]
    fn exposes_four_distinct_themes_with_unique_backgrounds() {
        assert_eq!(ThemeId::ALL.len(), 4);
        let bgs: std::collections::HashSet<_> = ThemeId::ALL
            .iter()
            .map(|t| format!("{:?}", t.palette().bg))
            .collect();
        assert_eq!(bgs.len(), 4);
    }
}
