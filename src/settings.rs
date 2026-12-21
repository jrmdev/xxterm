//! Reference-compatible display settings and terminal palettes.
use crate::session_store::SessionStore;
use eframe::egui::Color32;
use serde::Deserialize;
use std::{collections::HashMap, sync::OnceLock};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub font_family: String,
    pub font_size: u16,
    pub color_scheme: String,
    pub scrollback: usize,
    pub code_editor: String,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            font_family: "'Cascadia Code', 'Fira Code', 'JetBrains Mono', 'Consolas', monospace"
                .into(),
            font_size: 14,
            color_scheme: "one-dark".into(),
            scrollback: 50_000,
            code_editor: String::new(),
        }
    }
}
impl Settings {
    pub fn load(store: &SessionStore) -> Result<Self, String> {
        let mut settings = Self::default();
        if let Some(value) = store.get_setting("font_family")? {
            if !value.is_empty() {
                settings.font_family = value;
            }
        }
        if let Some(value) = store.get_setting("font_size")? {
            if let Ok(size) = value.parse::<u16>() {
                if size > 0 {
                    settings.font_size = size;
                }
            }
        }
        if let Some(value) = store.get_setting("color_scheme")? {
            if schemes().iter().any(|scheme| scheme.id == value) {
                settings.color_scheme = value;
            }
        }
        if let Some(value) = store.get_setting("scrollback")? {
            if let Ok(lines) = value.parse::<usize>() {
                if lines > 0 {
                    settings.scrollback = lines;
                }
            }
        }
        if let Some(value) = store.get_setting("code_editor_command")? {
            settings.code_editor = value;
        }
        Ok(settings)
    }
    pub fn save(&self, store: &SessionStore) -> Result<(), String> {
        if !(10..=24).contains(&self.font_size) {
            return Err("Font size must be between 10 and 24".into());
        }
        if self.scrollback < 1000 || self.scrollback > u32::MAX as usize {
            return Err("Scrollback must be between 1000 and 4294967295".into());
        }
        if !schemes()
            .iter()
            .any(|scheme| scheme.id == self.color_scheme)
        {
            return Err("Unknown color scheme".into());
        }
        store.set_settings(&[
            ("font_family", &self.font_family),
            ("font_size", &self.font_size.to_string()),
            ("color_scheme", &self.color_scheme),
            ("scrollback", &self.scrollback.to_string()),
            ("code_editor_command", self.code_editor.trim()),
        ])
    }
}

#[derive(Debug, Deserialize)]
pub struct Scheme {
    pub id: String,
    pub label: String,
    #[serde(deserialize_with = "deserialize_colors")]
    terminal: HashMap<String, Color32>,
    #[serde(deserialize_with = "deserialize_colors")]
    ui: HashMap<String, Color32>,
}
pub fn schemes() -> &'static [Scheme] {
    static SCHEMES: OnceLock<Vec<Scheme>> = OnceLock::new();
    SCHEMES.get_or_init(|| {
        let mut themes: Vec<Scheme> =
            serde_json::from_str(include_str!("color_schemes.json")).expect("bundled theme data");
        for theme in &mut themes {
            theme.resolve_ui_contrast();
        }
        themes
    })
}
pub fn scheme(id: &str) -> &'static Scheme {
    schemes()
        .iter()
        .find(|s| s.id == id)
        .or_else(|| schemes().iter().find(|s| s.id == "one-dark"))
        .expect("default theme")
}
impl Scheme {
    pub fn terminal(&self, key: &str, default: Color32) -> Color32 {
        self.terminal.get(key).copied().unwrap_or(default)
    }
    pub fn ui(&self, key: &str, default: Color32) -> Color32 {
        if let Some(&color) = self.ui.get(key) {
            return color;
        }
        // The reference derives unspecified UI tokens from its terminal theme.
        let (terminal_key, fallback) = match key {
            "background" | "surface" => ("background", Color32::from_rgb(30, 30, 30)),
            "text" => ("foreground", Color32::from_rgb(204, 204, 204)),
            "surfaceAlt" | "empty" | "input" | "progressTrack" => ("black", default),
            "surfaceHover" | "border" | "subtle" | "inputBorder" | "scrollbar" => {
                ("brightBlack", default)
            }
            "muted" => ("white", Color32::from_rgb(153, 153, 153)),
            "accent" => ("blue", Color32::from_rgb(78, 161, 255)),
            "accentHover" => (
                "brightBlue",
                self.terminal("blue", Color32::from_rgb(78, 161, 255)),
            ),
            "danger" => ("red", Color32::from_rgb(224, 108, 117)),
            "success" => ("green", Color32::from_rgb(114, 213, 164)),
            "warning" => ("yellow", Color32::from_rgb(220, 220, 170)),
            "selection" => (
                "selectionBackground",
                self.terminal("brightBlack", Color32::from_rgb(49, 52, 58)),
            ),
            "borderMuted" => return Color32::from_rgba_unmultiplied(255, 255, 255, 26),
            "overlay" => return Color32::from_rgba_unmultiplied(0, 0, 0, 143),
            _ => return default,
        };
        self.terminal(terminal_key, fallback)
    }
    // Resolve once at startup. ANSI black and brightBlack can both be the
    // terminal background (Gotham), so they are unreliable UI contrast hints.
    fn resolve_ui_contrast(&mut self) {
        let bg = self.background();
        let light = luminance(bg) > 0.179;
        let ink = if light {
            Color32::BLACK
        } else {
            Color32::WHITE
        };
        if light && !self.ui.contains_key("borderMuted") {
            self.ui
                .insert("borderMuted".into(), Color32::from_black_alpha(38));
        }

        // Keep fills on the same side of the palette as the panel, leaving
        // room for a single readable foreground on normal and selected rows.
        let mut surfaces = vec![bg];
        for (key, min, max) in [
            ("surface", 1.0, 1.25),
            ("surfaceAlt", 1.15, 1.6),
            ("input", 1.1, 1.6),
            ("progressTrack", 1.15, 1.6),
            ("surfaceHover", 1.32, 1.75),
            ("selection", 1.45, 1.85),
        ] {
            let raw = self.ui(key, bg);
            let fill = adjust_until(raw, bg, |c| {
                contrast(c, bg) <= max && contrast(c, ink) >= 4.6
            });
            let fill = adjust_until(fill, ink, |c| contrast(c, bg) >= min);
            self.ui.insert(key.into(), fill);
            surfaces.push(fill);
        }
        // The normal hover fill can be almost identical to the popup itself.
        let menu = self.ui["surfaceAlt"];
        let hover = self.ui["surfaceHover"];
        let menu_hover = if contrast(menu, hover) >= 1.4 {
            hover
        } else if contrast(menu, bg) >= 1.35 {
            bg
        } else {
            adjust_until(menu, ink, |c| contrast(c, menu) >= 1.4)
        };
        self.ui.insert("menuHover".into(), menu_hover);
        surfaces.push(menu_hover);
        let worst = surfaces
            .into_iter()
            .min_by(|a, b| contrast(*a, ink).total_cmp(&contrast(*b, ink)))
            .unwrap();
        for key in [
            "text",
            "muted",
            "subtle",
            "empty",
            "accent",
            "danger",
            "success",
            "warning",
            "scrollbar",
            "border",
            "inputBorder",
        ] {
            let minimum = match key {
                "scrollbar" => 3.0,
                "border" | "inputBorder" => 1.5,
                _ => 4.5,
            };
            let raw = self.ui(key, self.foreground());
            let color = adjust_until(raw, ink, |c| {
                contrast(c, worst) >= minimum
                    && contrast(c, bg) >= minimum
                    && (luminance(c) < luminance(worst)) == light
            });
            self.ui.insert(key.into(), color);
        }
    }

    pub fn background(&self) -> Color32 {
        self.terminal("background", Color32::from_rgb(30, 33, 39))
    }
    pub fn foreground(&self) -> Color32 {
        self.terminal("foreground", Color32::from_rgb(171, 178, 191))
    }
    pub fn ansi(&self, index: usize) -> Color32 {
        const NAMES: [&str; 16] = [
            "black",
            "red",
            "green",
            "yellow",
            "blue",
            "magenta",
            "cyan",
            "white",
            "brightBlack",
            "brightRed",
            "brightGreen",
            "brightYellow",
            "brightBlue",
            "brightMagenta",
            "brightCyan",
            "brightWhite",
        ];
        self.terminal(
            NAMES[index.min(15)],
            if index == 7 {
                Color32::from_rgb(229, 229, 229)
            } else {
                self.foreground()
            },
        )
    }
}

fn luminance(color: Color32) -> f32 {
    let [r, g, b, _] = eframe::egui::Rgba::from(color).to_array();
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: Color32, b: Color32) -> f32 {
    let a = luminance(a) + 0.05;
    let b = luminance(b) + 0.05;
    a.max(b) / a.min(b)
}

fn adjust_until(start: Color32, end: Color32, meets: impl Fn(Color32) -> bool) -> Color32 {
    (0..=100)
        .map(|step| start.lerp_to_gamma(end, step as f32 / 100.0))
        .find(|&color| meets(color))
        .unwrap_or(end)
}

fn deserialize_colors<'de, D>(deserializer: D) -> Result<HashMap<String, Color32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = HashMap::<String, String>::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .filter_map(|(key, value)| parse_color(&value).map(|color| (key, color)))
        .collect())
}

fn parse_color(value: &str) -> Option<Color32> {
    let value = value.trim();
    if let Some(value) = value.strip_prefix('#') {
        if value.len() != 6 {
            return None;
        }
        return Some(Color32::from_rgb(
            u8::from_str_radix(&value[0..2], 16).ok()?,
            u8::from_str_radix(&value[2..4], 16).ok()?,
            u8::from_str_radix(&value[4..6], 16).ok()?,
        ));
    }
    let components = value
        .strip_prefix("rgba(")?
        .strip_suffix(')')?
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>();
    if components.len() != 4 {
        return None;
    }
    let alpha: f32 = components[3].parse().ok()?;
    if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
        return None;
    }
    Some(Color32::from_rgba_unmultiplied(
        components[0].parse().ok()?,
        components[1].parse().ok()?,
        components[2].parse().ok()?,
        (alpha * 255.0).round() as u8,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_reference_schemes_are_available_and_have_colors() {
        assert_eq!(schemes().len(), 40);
        for scheme in schemes() {
            assert!(scheme.terminal.contains_key("foreground"));
            assert!(scheme.terminal.contains_key("background"));
        }
        assert_eq!(
            scheme("one-dark").background(),
            Color32::from_rgb(30, 33, 39)
        );
        assert_eq!(
            scheme("ayu-light").ansi(1),
            Color32::from_rgb(234, 108, 109)
        );
    }
    #[test]
    fn ui_theme_uses_reference_defaults_and_rgba_overrides() {
        // Check the source defaults before accessibility adjustments.
        let raw: Vec<Scheme> = serde_json::from_str(include_str!("color_schemes.json")).unwrap();
        let dark = raw.iter().find(|theme| theme.id == "one-dark").unwrap();
        assert_eq!(
            dark.ui("background", Color32::TRANSPARENT),
            dark.background()
        );
        assert_eq!(dark.ui("text", Color32::TRANSPARENT), dark.foreground());
        assert_eq!(dark.ui("surfaceHover", Color32::TRANSPARENT), dark.ansi(8));
        assert_eq!(dark.ui("accent", Color32::TRANSPARENT), dark.ansi(4));
        assert_eq!(dark.ui("borderMuted", Color32::TRANSPARENT).a(), 26);
        assert_eq!(
            scheme("ayu-light")
                .ui("borderMuted", Color32::TRANSPARENT)
                .a(),
            51
        );
        assert!(parse_color("rgba(1, 2, 3, 1.5)").is_none());
    }
    #[test]
    fn ui_contrast_covers_all_themes_and_row_states() {
        for theme in schemes() {
            let ui = |key| theme.ui(key, Color32::TRANSPARENT);
            assert!(
                contrast(ui("menuHover"), ui("surfaceAlt")) >= 1.35,
                "{}",
                theme.id
            );
            for surface in [
                "menuHover",
                "background",
                "surface",
                "surfaceAlt",
                "input",
                "surfaceHover",
                "selection",
            ] {
                for key in [
                    "text",
                    "muted",
                    "subtle",
                    "empty",
                    "accent",
                    "danger",
                    "success",
                    "warning",
                    "scrollbar",
                    "border",
                    "inputBorder",
                ] {
                    let ratio = contrast(ui(key), ui(surface));
                    let min = match key {
                        "scrollbar" => 3.0,
                        "border" | "inputBorder" => 1.5,
                        _ => 4.5,
                    };
                    assert!(ratio >= min, "{} {key} on {surface}: {ratio}", theme.id);
                }
            }
            for key in ["surfaceHover", "selection", "surfaceAlt"] {
                assert!(
                    contrast(ui(key), theme.background()) >= 1.15,
                    "{} {key}",
                    theme.id
                );
            }
        }
        let gotham = scheme("gotham");
        assert_eq!(gotham.ansi(8), gotham.background());
    }

    #[test]
    fn reference_settings_round_trip() {
        let store = SessionStore::in_memory().unwrap();
        let desired = Settings {
            font_size: 18,
            color_scheme: "ayu-light".into(),
            scrollback: 12_000,
            code_editor: "editor".into(),
            ..Settings::default()
        };
        desired.save(&store).unwrap();
        assert_eq!(Settings::load(&store).unwrap(), desired);
        let mut invalid = desired.clone();
        invalid.font_size = 2;
        assert!(invalid.save(&store).is_err());
        assert_eq!(Settings::load(&store).unwrap(), desired);
    }
}
