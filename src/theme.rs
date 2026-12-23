use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct Theme {
    pub is_light: bool,
    pub background: Rgb,
    pub surface: Rgb,
    pub foreground: Rgb,
    pub muted_fg: Rgb,
    pub accent: Rgb,
    pub accent_fg: Rgb,
    pub badge_bg: Rgb,
    pub badge_fg: Rgb,
    pub border: Rgb,
    pub error: Rgb,
    pub rounding: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub fn from_hex(s: &str) -> Option<Self> {
        let cleaned = s.trim().trim_start_matches('#');
        if cleaned.len() != 6 {
            return None;
        }
        let r = u8::from_str_radix(&cleaned[0..2], 16).ok()?;
        let g = u8::from_str_radix(&cleaned[2..4], 16).ok()?;
        let b = u8::from_str_radix(&cleaned[4..6], 16).ok()?;
        Some(Self { r, g, b })
    }

    pub fn rgba_css(self, alpha: f64) -> String {
        format!("rgba({}, {}, {}, {:.2})", self.r, self.g, self.b, alpha)
    }

    pub fn hex_css(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Relative luminance (WCAG 2.x).
    pub fn luminance(self) -> f64 {
        fn channel(c: u8) -> f64 {
            let v = c as f64 / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.r) + 0.7152 * channel(self.g) + 0.0722 * channel(self.b)
    }

    pub fn contrasting_fg(self) -> Self {
        if self.luminance() > 0.45 {
            Rgb {
                r: 0x0b,
                g: 0x0b,
                b: 0x0d,
            }
        } else {
            Rgb {
                r: 0xff,
                g: 0xff,
                b: 0xff,
            }
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        let accent = Rgb::from_hex("#ffd60a").unwrap();
        let badge_bg = accent;
        Self {
            is_light: false,
            background: Rgb::from_hex("#0d0d0f").unwrap(),
            surface: Rgb::from_hex("#18181b").unwrap(),
            foreground: Rgb::from_hex("#f4f4f5").unwrap(),
            muted_fg: Rgb::from_hex("#a1a1aa").unwrap(),
            accent,
            accent_fg: accent.contrasting_fg(),
            badge_bg,
            badge_fg: badge_bg.contrasting_fg(),
            border: Rgb::from_hex("#3f3f46").unwrap(),
            error: Rgb::from_hex("#ff453a").unwrap(),
            rounding: 8,
        }
    }
}

impl Theme {
    pub fn load_live() -> Self {
        let rounding = query_hyprland_rounding().unwrap_or(8).clamp(0, 14);
        let mut theme = Self {
            rounding,
            ..Self::default()
        };

        for path in candidate_theme_paths() {
            if let Ok(content) = fs::read_to_string(&path) {
                theme = Self::from_colors_toml(&content, rounding);
                break;
            }
        }
        theme
    }

    pub fn from_colors_toml(content: &str, rounding: i32) -> Self {
        let mut theme = Self {
            rounding: rounding.clamp(0, 14),
            ..Self::default()
        };

        // Normalize bare or commented lines so toml parsing succeeds across Omarchy theme styles.
        let mut mode: Option<String> = None;
        let get_color = |key: &str| -> Option<Rgb> {
            for raw in content.lines() {
                let line = strip_inline_comment(raw).trim();
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                if k.trim() != key {
                    continue;
                }
                let val = v.trim().trim_matches('"').trim_matches('\'');
                if let Some(rgb) = Rgb::from_hex(val) {
                    return Some(rgb);
                }
            }
            None
        };

        for raw in content.lines() {
            let line = strip_inline_comment(raw).trim();
            if let Some((k, v)) = line.split_once('=')
                && k.trim() == "mode"
            {
                mode = Some(v.trim().trim_matches('"').trim_matches('\'').to_lowercase());
            }
        }

        if let Some(bg) = get_color("background") {
            theme.background = bg;
        }
        if let Some(surface) = get_color("lighter_background").or_else(|| get_color("selection")) {
            theme.surface = surface;
        }
        if let Some(fg) = get_color("foreground") {
            theme.foreground = fg;
        }
        if let Some(mfg) = get_color("dark_foreground").or_else(|| get_color("muted")) {
            theme.muted_fg = mfg;
        }
        if let Some(acc) = get_color("accent") {
            theme.accent = acc;
            theme.accent_fg = acc.contrasting_fg();
        }
        let badge = get_color("yellow")
            .or_else(|| get_color("cyan"))
            .unwrap_or(theme.accent);
        theme.badge_bg = badge;
        theme.badge_fg = badge.contrasting_fg();

        if let Some(sel) = get_color("selection").or_else(|| get_color("muted")) {
            theme.border = sel;
        }
        if let Some(red) = get_color("red") {
            theme.error = red;
        }

        theme.is_light = match mode.as_deref() {
            Some("light") => true,
            Some("dark") => false,
            _ => theme.background.luminance() > 0.5,
        };

        theme
    }

    pub fn to_gtk_css(&self) -> String {
        let card_radius = self.rounding.clamp(4, 12);
        let badge_radius = (card_radius / 2).clamp(3, 8);
        let scrim_alpha = if self.is_light { 0.08 } else { 0.14 };
        let card_alpha = if self.is_light { 0.92 } else { 0.88 };
        let pending_alpha = if self.is_light { 0.18 } else { 0.22 };
        let hud_alpha = if self.is_light { 0.94 } else { 0.90 };
        let shadow_alpha = if self.is_light { 0.18 } else { 0.45 };

        format!(
            r#"
window.omalate-window {{
    background: transparent;
}}

.omalate-scrim {{
    background-color: rgba(0, 0, 0, {scrim_alpha:.2});
    transition: background-color 140ms ease;
}}

.omalate-scrim-peeking {{
    background-color: transparent;
}}

.omalate-card {{
    background-color: {card_bg};
    color: {fg};
    border: 1px solid {card_border};
    border-radius: {card_radius}px;
    padding: 5px 8px;
    box-shadow: 0 3px 12px rgba(0, 0, 0, {shadow_alpha:.2});
    transition: border-color 120ms ease, background-color 120ms ease;
}}

.omalate-card:hover {{
    border-color: {accent};
    background-color: {card_bg_hover};
}}

.omalate-card-text {{
    color: {fg};
    font-weight: 500;
    line-height: 1.25;
}}

.omalate-card-pending {{
    background-color: {pending_bg};
    border: 1.5px solid {pending_border};
    border-radius: {card_radius}px;
}}

button.omalate-nuance-badge {{
    background-color: {badge_bg};
    background-image: none;
    color: {badge_fg};
    border-radius: 999px;
    padding: 0 6px;
    font-size: 11px;
    font-weight: 700;
    min-height: 20px;
    min-width: 20px;
    border: none;
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.28);
}}

button.omalate-nuance-badge:hover {{
    background-image: none;
    filter: brightness(1.08);
}}

.omalate-hud {{
    background-color: {hud_bg};
    color: {fg};
    border: 1px solid {hud_border};
    border-radius: 999px;
    padding: 6px 14px;
    box-shadow: 0 6px 24px rgba(0, 0, 0, {shadow_alpha:.2});
}}

.omalate-hud-peeking {{
    opacity: 0.72;
}}

.omalate-hud-title {{
    color: {fg};
    font-weight: 600;
    font-size: 12px;
}}

.omalate-hud-meta {{
    color: {muted_fg};
    font-size: 11px;
}}

.omalate-hud-error {{
    color: {error};
    font-weight: 600;
    font-size: 12px;
}}

.omalate-hud-toast {{
    color: {accent};
    font-weight: 600;
    font-size: 12px;
}}

.omalate-keycap {{
    background-color: {keycap_bg};
    color: {fg};
    border: 1px solid {border};
    border-radius: 4px;
    padding: 1px 5px;
    font-size: 10px;
    font-weight: 600;
}}

popover.omalate-popover > contents {{
    background-color: {popover_bg};
    color: {fg};
    border: 1px solid {accent_soft};
    border-radius: {card_radius}px;
    padding: 10px 12px;
    box-shadow: 0 8px 28px rgba(0, 0, 0, {shadow_alpha:.2});
}}

.omalate-popover-lang {{
    background-color: {keycap_bg};
    color: {accent};
    border-radius: 4px;
    padding: 1px 6px;
    font-size: 10px;
    font-weight: 700;
}}

.omalate-popover-translation {{
    color: {fg};
    font-size: 14px;
    font-weight: 600;
}}

.omalate-popover-nuance {{
    background-color: {nuance_box_bg};
    color: {fg};
    border-left: 2.5px solid {badge_bg};
    border-radius: 4px;
    padding: 6px 8px;
    font-size: 12px;
}}

.omalate-popover-original {{
    color: {muted_fg};
    font-size: 12px;
}}

.omalate-popover-btn {{
    background-color: {keycap_bg};
    color: {fg};
    border: 1px solid {border};
    border-radius: {badge_radius}px;
    padding: 4px 10px;
    font-size: 11px;
    font-weight: 600;
}}

.omalate-popover-btn:hover {{
    border-color: {accent};
}}
"#,
            scrim_alpha = scrim_alpha,
            card_bg = self.surface.rgba_css(card_alpha),
            card_bg_hover = self.surface.rgba_css(0.96),
            card_border = self.accent.rgba_css(0.50),
            card_radius = card_radius,
            shadow_alpha = shadow_alpha,
            fg = self.foreground.hex_css(),
            accent = self.accent.hex_css(),
            accent_soft = self.accent.rgba_css(0.65),
            pending_bg = self.accent.rgba_css(pending_alpha),
            pending_border = self.accent.rgba_css(0.85),
            badge_bg = self.badge_bg.hex_css(),
            badge_fg = self.badge_fg.hex_css(),
            badge_radius = badge_radius,
            hud_bg = self.background.rgba_css(hud_alpha),
            hud_border = self.border.hex_css(),
            muted_fg = self.muted_fg.hex_css(),
            error = self.error.hex_css(),
            keycap_bg = self.surface.hex_css(),
            border = self.border.hex_css(),
            popover_bg = self.background.rgba_css(0.96),
            nuance_box_bg = self.surface.rgba_css(0.85),
        )
    }
}

fn candidate_theme_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".local/state/omarchy/current/theme/colors.toml"));
        paths.push(home.join(".config/omarchy/current/theme/colors.toml"));
    }
    paths
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => {
                // Keep bare hex colors like `background = #eff1f5` intact.
                let after = &line[idx + 1..];
                let looks_like_hex = after.len() >= 6
                    && after[..6].chars().all(|c| c.is_ascii_hexdigit())
                    && after[6..]
                        .chars()
                        .next()
                        .map(|c| c.is_whitespace() || c == '#')
                        .unwrap_or(true);
                if !looks_like_hex {
                    return &line[..idx];
                }
            }
            _ => {}
        }
    }
    line
}

#[derive(Deserialize)]
struct HyprIntOption {
    #[serde(default)]
    int: Option<i32>,
}

fn query_hyprland_rounding() -> Option<i32> {
    let output = Command::new("hyprctl")
        .args(["getoption", "decoration:rounding", "-j"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let parsed: HyprIntOption = serde_json::from_slice(&output.stdout).ok()?;
    parsed.int
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dark_theme_with_comments() {
        let toml = r##"
mode = "dark"
accent = "#d1d1d6" # silver accent
background = "#070708"
lighter_background = "#131314"
foreground = "#ffffff"
yellow = "#ffd60a"
"##;
        let t = Theme::from_colors_toml(toml, 12);
        assert!(!t.is_light);
        assert_eq!(t.background, Rgb::from_hex("#070708").unwrap());
        assert_eq!(t.accent, Rgb::from_hex("#d1d1d6").unwrap());
        assert_eq!(t.badge_bg, Rgb::from_hex("#ffd60a").unwrap());
        // Light accent needs dark contrasting text.
        assert!(t.accent_fg.luminance() < 0.1);
        assert!(t.badge_fg.luminance() < 0.1);
        assert_eq!(t.rounding, 12);
    }

    #[test]
    fn parses_light_theme_with_bare_values() {
        let toml = r#"
mode = light
background = #eff1f5
foreground = #4c4f69
accent = #1e66f5
"#;
        let t = Theme::from_colors_toml(toml, 6);
        assert!(t.is_light);
        assert_eq!(t.background, Rgb::from_hex("#eff1f5").unwrap());
        assert_eq!(t.accent, Rgb::from_hex("#1e66f5").unwrap());
        // Blue accent needs white contrasting text.
        assert!(t.accent_fg.luminance() > 0.9);
    }
}
