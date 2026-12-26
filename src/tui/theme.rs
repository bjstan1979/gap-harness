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
            Self::Vesper => "oled",
            _ => "dark",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::System => "Follows terminal default palette & background",
            Self::TokyoNight => "Indigo · mist blue & lavender",
            Self::Vesper => "Obsidian · copper & seafoam",
            Self::GruvboxDark => "Charcoal · warm linen & sage",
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
                muted: Color::Reset,
                border: Color::DarkGray,
                input_hint: Color::Reset,
                input_border: Color::DarkGray,

                accent: Color::Cyan,
                accent_alt: Color::Magenta,
                info: Color::LightBlue,
                success: Color::Green,
                warning: Color::Yellow,
                error: Color::Rgb(230, 150, 156),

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
            // Tokyo Night with softer blues and a neutral reading foreground.
            Self::TokyoNight => ThemePalette {
                bg: Color::Rgb(26, 27, 38),
                overlay_bg: Color::Rgb(32, 34, 48),
                selection_bg: Color::Rgb(57, 73, 104),
                selection_fg: Color::Rgb(220, 228, 246),
                active_bg: Color::Rgb(48, 61, 89),
                active_fg: Color::Rgb(197, 218, 245),

                text: Color::Rgb(191, 198, 218),
                text_bright: Color::Rgb(215, 221, 239),
                text_secondary: Color::Rgb(165, 174, 200),
                muted: Color::Rgb(144, 155, 184),
                border: Color::Rgb(70, 79, 105),
                input_hint: Color::Rgb(137, 148, 177),
                input_border: Color::Rgb(59, 66, 91),

                accent: Color::Rgb(141, 197, 223),
                accent_alt: Color::Rgb(183, 165, 223),
                info: Color::Rgb(145, 175, 227),
                success: Color::Rgb(159, 199, 156),
                warning: Color::Rgb(217, 181, 126),
                error: Color::Rgb(229, 143, 158),

                pill_bg: Color::Rgb(40, 46, 65),
                pill_fg: Color::Rgb(157, 204, 228),
                pill_muted: Color::Rgb(165, 174, 200),
                toast_bg: Color::Rgb(38, 57, 54),
                toast_fg: Color::Rgb(178, 213, 177),
                scroll_badge_bg: Color::Rgb(61, 52, 48),
                scroll_badge_fg: Color::Rgb(224, 195, 151),

                md_h1: Color::Rgb(158, 201, 230),
                md_h2: Color::Rgb(183, 165, 223),
                md_h3: Color::Rgb(178, 190, 218),
                md_code_fg: Color::Rgb(217, 191, 151),
                md_math: Color::Rgb(148, 200, 198),
                md_syntax: Color::Rgb(116, 127, 158),
                code_keyword: Color::Rgb(183, 165, 223),
                code_type: Color::Rgb(141, 197, 223),
                code_string: Color::Rgb(159, 199, 156),
            },

            // Soft-contrast Vesper on deep obsidian black (tamed luminance for long sessions)
            Self::Vesper => ThemePalette {
                bg: Color::Rgb(13, 13, 13),
                overlay_bg: Color::Rgb(22, 22, 21),
                selection_bg: Color::Rgb(70, 59, 51),
                selection_fg: Color::Rgb(222, 211, 199),
                active_bg: Color::Rgb(53, 46, 41),
                active_fg: Color::Rgb(221, 196, 170),

                text: Color::Rgb(183, 181, 177),
                text_bright: Color::Rgb(209, 206, 200),
                text_secondary: Color::Rgb(162, 159, 153),
                muted: Color::Rgb(137, 134, 129),
                border: Color::Rgb(55, 53, 51),
                input_hint: Color::Rgb(131, 128, 124),
                input_border: Color::Rgb(48, 46, 44),

                accent: Color::Rgb(206, 164, 127),
                accent_alt: Color::Rgb(134, 182, 169),
                info: Color::Rgb(148, 170, 186),
                success: Color::Rgb(141, 187, 164),
                warning: Color::Rgb(208, 176, 120),
                error: Color::Rgb(217, 135, 129),

                pill_bg: Color::Rgb(34, 33, 32),
                pill_fg: Color::Rgb(166, 200, 185),
                pill_muted: Color::Rgb(166, 163, 158),
                toast_bg: Color::Rgb(29, 48, 43),
                toast_fg: Color::Rgb(162, 201, 185),
                scroll_badge_bg: Color::Rgb(52, 43, 34),
                scroll_badge_fg: Color::Rgb(212, 182, 142),

                md_h1: Color::Rgb(206, 164, 127),
                md_h2: Color::Rgb(134, 182, 169),
                md_h3: Color::Rgb(183, 181, 177),
                md_code_fg: Color::Rgb(209, 181, 142),
                md_math: Color::Rgb(147, 185, 176),
                md_syntax: Color::Rgb(105, 102, 98),
                code_keyword: Color::Rgb(206, 164, 127),
                code_type: Color::Rgb(148, 170, 186),
                code_string: Color::Rgb(134, 182, 169),
            },

            // Gruvbox with a quieter linen foreground and sage accents.
            Self::GruvboxDark => ThemePalette {
                bg: Color::Rgb(40, 40, 40),
                overlay_bg: Color::Rgb(48, 46, 43),
                selection_bg: Color::Rgb(87, 74, 57),
                selection_fg: Color::Rgb(233, 217, 188),
                active_bg: Color::Rgb(73, 64, 51),
                active_fg: Color::Rgb(229, 209, 170),

                text: Color::Rgb(212, 198, 174),
                text_bright: Color::Rgb(230, 216, 190),
                text_secondary: Color::Rgb(187, 174, 153),
                muted: Color::Rgb(160, 149, 133),
                border: Color::Rgb(85, 78, 69),
                input_hint: Color::Rgb(160, 149, 132),
                input_border: Color::Rgb(74, 68, 62),

                accent: Color::Rgb(163, 193, 154),
                accent_alt: Color::Rgb(212, 158, 171),
                info: Color::Rgb(148, 184, 175),
                success: Color::Rgb(182, 196, 126),
                warning: Color::Rgb(224, 181, 110),
                error: Color::Rgb(235, 146, 128),

                pill_bg: Color::Rgb(57, 53, 49),
                pill_fg: Color::Rgb(222, 192, 145),
                pill_muted: Color::Rgb(191, 177, 156),
                toast_bg: Color::Rgb(54, 61, 45),
                toast_fg: Color::Rgb(197, 211, 153),
                scroll_badge_bg: Color::Rgb(70, 59, 45),
                scroll_badge_fg: Color::Rgb(229, 193, 135),

                md_h1: Color::Rgb(224, 183, 126),
                md_h2: Color::Rgb(163, 193, 154),
                md_h3: Color::Rgb(206, 189, 163),
                md_code_fg: Color::Rgb(224, 178, 136),
                md_math: Color::Rgb(157, 195, 175),
                md_syntax: Color::Rgb(132, 121, 107),
                code_keyword: Color::Rgb(212, 158, 171),
                code_type: Color::Rgb(148, 184, 175),
                code_string: Color::Rgb(182, 196, 126),
            },
        }
    }

    fn path() -> Result<PathBuf> {
        Ok(crate::agent::home_dir()
            .context("Home directory unavailable")?
            .join(".gap-harness/theme.json"))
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

    #[test]
    fn reading_and_control_colors_keep_contrast() {
        for theme in ThemeId::ALL {
            let t = theme.palette();
            let check = |fg, bg, minimum| {
                let ratio = (luminance(fg) + 0.05) / (luminance(bg) + 0.05);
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
            check(t.text, t.bg, 7.0);
            for fg in [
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
                t.code_keyword,
                t.code_type,
                t.code_string,
            ] {
                check(fg, t.bg, 4.5);
                check(fg, t.overlay_bg, 4.5);
            }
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
