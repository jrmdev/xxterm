//! System font discovery and loading; call off the UI thread.
use ab_glyph::Font;
use anyhow::{anyhow, Result};
use font_kit::{
    family_name::FamilyName,
    handle::Handle,
    properties::{Properties, Style, Weight},
    source::SystemSource,
};

pub struct FaceData {
    pub bytes: Vec<u8>,
    pub index: u32,
    /// Positive ascent and descent in ems from the platform font engine.
    pub vertical_metrics: Option<[f32; 2]>,
}
pub struct FontData {
    pub regular: FaceData,
    pub family: String,
    pub bold: Option<FaceData>,
    pub italic: Option<FaceData>,
    pub bold_italic: Option<FaceData>,
}

pub fn list_monospace() -> Result<Vec<String>> {
    let source = SystemSource::new();
    let mut names: Vec<_> = source
        .all_families()
        .map_err(|e| anyhow!("{e}"))?
        .into_iter()
        .filter(|name| {
            source
                .select_family_by_name(name)
                .ok()
                .and_then(|family| family.fonts().first().cloned())
                .and_then(|handle| handle.load().ok())
                .is_some_and(|font| font.is_monospace())
                && load_face(&source, name, Properties::new()).is_some()
        })
        .collect();
    names.sort_unstable_by_key(|name| name.to_lowercase());
    names.dedup();
    Ok(names)
}

pub fn families(css: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut value = String::new();
    let mut quote = None;
    let mut escaped = false;
    for ch in css.chars().chain(std::iter::once(',')) {
        if escaped {
            value.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quote.is_some() => escaped = true,
            '\'' | '"' if quote == Some(ch) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(ch),
            ',' if quote.is_none() => {
                let name = value.trim();
                if !name.is_empty() && !name.eq_ignore_ascii_case("monospace") {
                    result.push(name.to_string());
                }
                value.clear();
            }
            _ => value.push(ch),
        }
    }
    result
}

pub fn load(css: &str) -> Result<FontData> {
    let source = SystemSource::new();
    for family in families(css) {
        let Some(regular) = load_face(&source, &family, Properties::new()) else {
            continue;
        };
        let mut bold = Properties::new();
        bold.weight(Weight::BOLD);
        let mut italic = Properties::new();
        italic.style(Style::Italic);
        let mut bold_italic = Properties::new();
        bold_italic.style(Style::Italic).weight(Weight::BOLD);
        return Ok(FontData {
            regular,
            bold: load_face(&source, &family, bold),
            italic: load_face(&source, &family, italic),
            bold_italic: load_face(&source, &family, bold_italic),
            family,
        });
    }
    Err(anyhow!("No requested font family is installed"))
}

/// Load symbol and Powerline faces that egui can use when the primary terminal
/// font does not contain a terminal glyph. Keep this list small: each face is
/// rasterized lazily, but very long fallback chains slow font lookup.
pub fn load_terminal_fallbacks(css: &str, primary: &str) -> Vec<(String, FaceData)> {
    let source = SystemSource::new();
    // Honor the font stack the user supplied, including non-Powerline faces.
    let mut loaded: Vec<_> = families(css)
        .into_iter()
        .filter(|family| !family.eq_ignore_ascii_case(primary))
        .filter_map(|family| {
            load_face(&source, &family, Properties::new()).map(|face| (family, face))
        })
        .collect();
    let mut candidates = Vec::new();
    if let Ok(installed) = source.all_families() {
        let mut symbols = installed
            .into_iter()
            .filter(|family| {
                let lower = family.to_ascii_lowercase();
                lower.contains("nerd")
                    || lower.contains("powerline")
                    || lower.contains("symbol")
                    || lower.contains("private use")
            })
            .collect::<Vec<_>>();
        symbols.sort_unstable_by_key(|family| family.to_ascii_lowercase());
        candidates.extend(symbols);
    }
    candidates.extend([
        "Cascadia Code PL".to_owned(),
        "MesloLGS NF".to_owned(),
        "CaskaydiaCove NF".to_owned(),
        "FiraCode Nerd Font Mono".to_owned(),
        "Symbols Nerd Font Mono".to_owned(),
    ]);
    let mut symbol_count = 0;
    for family in candidates {
        if family.eq_ignore_ascii_case(primary)
            || loaded
                .iter()
                .any(|(name, _): &(String, FaceData)| name.eq_ignore_ascii_case(&family))
        {
            continue;
        }
        if let Some(face) = load_face(&source, &family, Properties::new()) {
            if has_glyph(&face, '\u{e0b0}') {
                loaded.push((family, face));
                symbol_count += 1;
                if symbol_count >= 8 {
                    break;
                }
            }
        }
    }
    for family in ["Segoe UI Emoji", "Noto Sans Symbols 2", "Noto Emoji"] {
        if !family.eq_ignore_ascii_case(primary)
            && !loaded
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(family))
        {
            if let Some(face) = load_face(&source, family, Properties::new()) {
                loaded.push((family.into(), face));
            }
        }
    }
    // The circled Hangul character used by Kali prompts lives in CJK fonts.
    if !loaded.iter().any(|(_, face)| has_glyph(face, '㉿')) {
        for family in [
            "Malgun Gothic",
            "Apple SD Gothic Neo",
            "Noto Sans CJK KR",
            "MS Gothic",
        ] {
            if let Some(face) = load_face(&source, family, Properties::new()) {
                if has_glyph(&face, '㉿') {
                    loaded.push((family.into(), face));
                    break;
                }
            }
        }
    }
    loaded
}

fn has_glyph(face: &FaceData, character: char) -> bool {
    ab_glyph::FontRef::try_from_slice_and_index(&face.bytes, face.index)
        .is_ok_and(|font| font.glyph_id(character).0 != 0)
}

fn load_face(source: &SystemSource, family: &str, properties: Properties) -> Option<FaceData> {
    let handle = source
        .select_best_match(&[FamilyName::Title(family.to_string())], &properties)
        .ok()?;
    let (bytes, index) = match &handle {
        Handle::Path { path, font_index } => match std::fs::read(path) {
            Ok(bytes) => (bytes, *font_index),
            Err(_) => return None,
        },
        Handle::Memory { bytes, font_index } => (bytes.as_ref().clone(), *font_index),
    };
    ab_glyph::FontRef::try_from_slice_and_index(&bytes, index).ok()?;
    let vertical_metrics = handle.load().ok().and_then(|font| {
        let m = font.metrics();
        let em = m.units_per_em as f32;
        (em > 0.0 && m.ascent > 0.0 && m.descent <= 0.0).then(|| [m.ascent / em, -m.descent / em])
    });
    Some(FaceData {
        bytes,
        index,
        vertical_metrics,
    })
}

pub fn to_css(family: &str) -> String {
    format!(
        "\"{}\", monospace",
        family.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extracts_reference_font_fallbacks() {
        assert_eq!(
            families("'Cascadia Code', 'Fira Code', monospace"),
            ["Cascadia Code", "Fira Code"]
        );
        assert_eq!(families(&to_css("Consolas")), ["Consolas"]);
        assert_eq!(
            families(&to_css("Font, with \"quotes\" and \\slashes")),
            ["Font, with \"quotes\" and \\slashes"]
        );
    }
    #[test]
    fn loads_an_installed_monospace_font_if_available() {
        let fonts = list_monospace().unwrap();
        if let Some(name) = fonts.first() {
            let data = load(&to_css(name)).unwrap();
            assert!(!data.regular.bytes.is_empty());
            assert_eq!(&data.family, name);
            for face in [data.bold, data.italic, data.bold_italic]
                .into_iter()
                .flatten()
            {
                assert!(
                    ab_glyph::FontRef::try_from_slice_and_index(&face.bytes, face.index).is_ok()
                );
            }
        }
    }
}
