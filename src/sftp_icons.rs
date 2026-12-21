use ab_glyph::{Font, FontRef};
use eframe::egui::{self, Color32, ColorImage};
use ttf_parser::{colr, Face, GlyphId, RgbaColor};
use xxterm::fonts::FaceData;

const ICONS: &[&str] = &[
    "🔗", "📁", "📦", "⚙️", "📊", "🗄️", "📕", "📃", "🖼️", "🎞️", "🎵", "🔑", "📝", "📄",
];

// Segoe UI Emoji uses solid COLR layers. Leave more complex glyphs to the text fallback.
#[derive(Default)]
struct Layers {
    current: Option<GlyphId>,
    solids: Vec<(GlyphId, RgbaColor)>,
    unsupported: bool,
}

impl colr::Painter<'_> for Layers {
    fn outline_glyph(&mut self, id: GlyphId) {
        self.current = Some(id);
    }
    fn paint(&mut self, paint: colr::Paint<'_>) {
        match (self.current, paint) {
            (Some(id), colr::Paint::Solid(color)) => self.solids.push((id, color)),
            _ => self.unsupported = true,
        }
    }
    fn push_clip(&mut self) {
        self.unsupported = true;
    }
    fn push_clip_box(&mut self, _: colr::ClipBox) {
        self.unsupported = true;
    }
    fn pop_clip(&mut self) {}
    fn push_layer(&mut self, _: colr::CompositeMode) {
        self.unsupported = true;
    }
    fn pop_layer(&mut self) {}
    fn push_transform(&mut self, _: ttf_parser::Transform) {
        self.unsupported = true;
    }
    fn pop_transform(&mut self) {}
}

fn rasterize(face: &Face<'_>, font: &FontRef<'_>, icon: &str) -> Option<ColorImage> {
    let mut layers = Layers::default();
    face.paint_color_glyph(
        face.glyph_index(icon.chars().next()?)?,
        0,
        RgbaColor::new(0, 0, 0, 255),
        &mut layers,
    )?;
    if layers.unsupported {
        return None;
    }
    let mut bounds = egui::Rect::NOTHING;
    let mut outlines = Vec::new();
    for (id, color) in layers.solids {
        let outline = font.outline_glyph(ab_glyph::GlyphId(id.0).with_scale(36.0))?;
        let rect = outline.px_bounds();
        bounds.extend_with(egui::pos2(rect.min.x, rect.min.y));
        bounds.extend_with(egui::pos2(rect.max.x, rect.max.y));
        outlines.push((outline, color));
    }
    let n = bounds.width().max(bounds.height()) as usize;
    if !(1..=128).contains(&n) {
        return None;
    }
    let mut image = ColorImage::filled([n, n], Color32::TRANSPARENT);
    for (outline, color) in outlines {
        let min = outline.px_bounds().min;
        let left = (min.x - bounds.left()) as usize + (n - bounds.width() as usize) / 2;
        let top = (min.y - bounds.top()) as usize + (n - bounds.height() as usize) / 2;
        outline.draw(|x, y, coverage| {
            let pixel = &mut image[(left + x as usize, top + y as usize)];
            let alpha = (coverage * color.alpha as f32).round() as u8;
            *pixel = pixel.blend(Color32::from_rgba_unmultiplied(
                color.red,
                color.green,
                color.blue,
                alpha,
            ));
        });
    }
    Some(image)
}

fn key(icon: &str) -> egui::Id {
    egui::Id::new(("sftp-icon", icon))
}

pub fn install(ctx: &egui::Context, data: &FaceData) {
    let Ok(face) = Face::parse(&data.bytes, data.index) else {
        return;
    };
    let Ok(font) = FontRef::try_from_slice_and_index(&data.bytes, data.index) else {
        return;
    };
    for &icon in ICONS {
        if let Some(image) = rasterize(&face, &font, icon) {
            let texture = ctx.load_texture(icon, image, egui::TextureOptions::LINEAR);
            ctx.data_mut(|d| d.insert_temp(key(icon), texture));
        }
    }
}

pub fn texture(ctx: &egui::Context, icon: &str) -> Option<egui::TextureHandle> {
    ctx.data(|d| d.get_temp(key(icon)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Self-created MIT-licensed fixture: U+1F517 is two adjacent rectangular
    // TrueType outlines with a red/blue COLR v0 palette. No OS fonts required.
    const FONT: &[u8] = include_bytes!("testdata/sftp-colr-v0.ttf");

    #[test]
    fn installs_supported_colors_and_leaves_missing_icons_to_text_fallback() {
        let face = Face::parse(FONT, 0).unwrap();
        let font = FontRef::try_from_slice_and_index(FONT, 0).unwrap();
        let link = rasterize(&face, &font, "🔗").expect("solid COLR v0 texture");
        assert!(link.pixels.contains(&Color32::RED));
        assert!(link.pixels.contains(&Color32::BLUE));

        let ctx = egui::Context::default();
        install(
            &ctx,
            &FaceData {
                bytes: FONT.to_vec(),
                index: 0,
                vertical_metrics: None,
            },
        );
        assert!(texture(&ctx, "🔗").is_some());
        assert!(texture(&ctx, "📁").is_none());
    }
}
