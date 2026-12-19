//! Shelf-packed RGBA8 glyph atlas; the platform rasterizer (`raster`) loads fonts, resolves
//! fallback glyphs, and draws one glyph bitmap at a time.

use std::collections::HashMap;

#[cfg(target_os = "macos")]
#[path = "coretext.rs"]
mod raster;
#[cfg(not(target_os = "macos"))]
#[path = "none.rs"]
mod raster;

#[cfg(target_os = "macos")]
pub use raster::resolve_coretext_font_name;

/// Width and height (in pixels) of the square glyph atlas texture.
pub const ATLAS_SIZE: u32 = 2048;

/// Transparent border around every glyph bitmap so bilinear sampling never bleeds neighbours.
const PAD: u32 = 2;
const MAX_GLYPH_DIM: u32 = 256;
const MIN_FONT_PX: f32 = 8.0;

/// Cache key identifying a rasterized glyph variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    pub bold: bool,
    pub italic: bool,
}

/// Terminal cell dimensions in physical pixels.
#[derive(Debug, Clone, Copy)]
pub struct CellMetrics {
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
}

/// Atlas placement and rendering metadata for a single cached glyph.
#[derive(Debug, Clone, Copy)]
pub struct AtlasGlyph {
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub offset_px: [f32; 2],
    pub size_px: [f32; 2],
    pub is_color: bool,
}

/// Pending sub-rectangle upload into the GPU RGBA8 glyph atlas texture.
#[derive(Debug, Clone)]
pub struct AtlasUpload {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// CPU-side glyph rasterizer and shelf-packed `2048x2048` RGBA8 atlas.
pub struct GlyphAtlas {
    font_family: String,
    font_size_pt: f32,
    scale_factor: f32,
    fonts: raster::Fonts,
    metrics: CellMetrics,
    cache: HashMap<GlyphKey, Option<AtlasGlyph>>,
    uploads: Vec<AtlasUpload>,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
    needs_clear: bool,
    atlas_full: bool,
}

impl CellMetrics {
    /// Monospace proportions guessed from the pixel size when no font could be loaded.
    fn estimate(px_size: f64) -> Self {
        Self {
            cell_w: (px_size * 0.6).ceil().max(1.0) as f32,
            cell_h: px_size.ceil().max(1.0) as f32,
            baseline: (px_size * 0.8).ceil() as f32,
        }
    }
}

impl GlyphAtlas {
    /// Creates a new glyph atlas configured for `font_family` and `font_size_pt` at `scale_factor`.
    pub fn new(font_family: &str, font_size_pt: f32, scale_factor: f32) -> Self {
        let (fonts, metrics) = raster::Fonts::new(font_family, px_size(font_size_pt, scale_factor));
        Self {
            font_family: font_family.to_owned(),
            font_size_pt,
            scale_factor,
            fonts,
            metrics,
            cache: HashMap::new(),
            uploads: Vec::new(),
            cursor_x: 0,
            cursor_y: 0,
            shelf_h: 0,
            needs_clear: false,
            atlas_full: false,
        }
    }

    /// Updates font family, size, or scale factor, clearing the atlas if any changed.
    pub fn set_font(&mut self, font_family: &str, font_size_pt: f32, scale_factor: f32) {
        if self.font_family == font_family
            && self.font_size_pt.to_bits() == font_size_pt.to_bits()
            && self.scale_factor.to_bits() == scale_factor.to_bits()
        {
            return;
        }
        let (fonts, metrics) = raster::Fonts::new(font_family, px_size(font_size_pt, scale_factor));
        self.font_family.clear();
        self.font_family.push_str(font_family);
        self.font_size_pt = font_size_pt;
        self.scale_factor = scale_factor;
        self.fonts = fonts;
        self.metrics = metrics;
        self.cache.clear();
        self.uploads.clear();
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.shelf_h = 0;
        self.needs_clear = true;
        self.atlas_full = false;
    }

    /// Returns `true` if the atlas ran out of shelf space during the current frame.
    pub fn is_full(&self) -> bool {
        self.atlas_full
    }

    /// Clears the atlas at the start of a frame if a previous frame filled it.
    pub fn begin_frame(&mut self) {
        if self.atlas_full {
            self.cache.clear();
            self.uploads.clear();
            self.cursor_x = 0;
            self.cursor_y = 0;
            self.shelf_h = 0;
            self.needs_clear = true;
            self.atlas_full = false;
        }
    }

    /// Returns the physical-pixel terminal cell metrics for the current font.
    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    /// Returns cached glyph info or rasterizes and shelf-packs it into the atlas.
    pub fn get_or_insert(&mut self, key: GlyphKey) -> Option<AtlasGlyph> {
        if let Some(&cached) = self.cache.get(&key) {
            return cached;
        }

        if self.atlas_full {
            return None;
        }

        if key.ch == ' ' {
            self.cache.insert(key, None);
            return None;
        }

        // Ink box is `[x, y, w, h]` in pixels, y pointing up from the baseline.
        let Some((glyph, [bx, by, bw, bh])) = self.fonts.resolve(key) else {
            self.cache.insert(key, None);
            return None;
        };
        if bw <= 0.0 || bh <= 0.0 {
            self.cache.insert(key, None);
            return None;
        }

        let x0 = bx.floor();
        let y0 = by.floor();
        let x1 = (bx + bw).ceil();
        let y1 = (by + bh).ceil();

        let max_inner = f64::from(MAX_GLYPH_DIM - PAD * 2);
        let w = ((x1 - x0).clamp(1.0, max_inner) as u32) + PAD * 2;
        let h = ((y1 - y0).clamp(1.0, max_inner) as u32) + PAD * 2;

        if !self.can_alloc_shelf(w, h) {
            self.atlas_full = true;
            return None;
        }

        let rgba = glyph.rasterize(x0, y0, w, h)?;
        let (x, y) = self.alloc_shelf(w, h)?;

        let atlas_f = ATLAS_SIZE as f32;
        let pad_f = f64::from(PAD);
        let baseline_in_bitmap = f64::from(h) - pad_f + y0;
        let atlas_glyph = AtlasGlyph {
            uv_min: [x as f32 / atlas_f, y as f32 / atlas_f],
            uv_max: [(x + w) as f32 / atlas_f, (y + h) as f32 / atlas_f],
            offset_px: [
                (x0 - pad_f) as f32,
                (f64::from(self.metrics.baseline) - baseline_in_bitmap) as f32,
            ],
            size_px: [w as f32, h as f32],
            is_color: glyph.is_color(),
        };

        self.uploads.push(AtlasUpload {
            x,
            y,
            width: w,
            height: h,
            rgba,
        });
        self.cache.insert(key, Some(atlas_glyph));
        Some(atlas_glyph)
    }

    /// Returns `true` once if the GPU atlas texture must be cleared before applying uploads.
    pub fn take_needs_clear(&mut self) -> bool {
        std::mem::take(&mut self.needs_clear)
    }

    /// Drains and returns pending RGBA8 sub-rectangle uploads for the GPU texture.
    pub fn take_uploads(&mut self) -> Vec<AtlasUpload> {
        std::mem::take(&mut self.uploads)
    }

    fn can_alloc_shelf(&self, w: u32, h: u32) -> bool {
        if w > ATLAS_SIZE || h > ATLAS_SIZE {
            return false;
        }
        if self.cursor_x + w > ATLAS_SIZE {
            self.cursor_y + self.shelf_h + h <= ATLAS_SIZE
        } else {
            self.cursor_y + h <= ATLAS_SIZE
        }
    }

    fn alloc_shelf(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w > ATLAS_SIZE || h > ATLAS_SIZE {
            return None;
        }
        if self.cursor_x + w > ATLAS_SIZE {
            let next_y = self.cursor_y + self.shelf_h;
            if next_y + h > ATLAS_SIZE {
                return None;
            }
            self.cursor_y = next_y;
            self.cursor_x = 0;
            self.shelf_h = 0;
        } else if self.cursor_y + h > ATLAS_SIZE {
            return None;
        }

        let x = self.cursor_x;
        let y = self.cursor_y;
        self.cursor_x += w;
        self.shelf_h = self.shelf_h.max(h);
        Some((x, y))
    }
}

fn px_size(font_size_pt: f32, scale_factor: f32) -> f64 {
    f64::from((font_size_pt * scale_factor).max(MIN_FONT_PX))
}

// The assertions name CoreText fonts (Monaco, Menlo, SF Mono) and Apple Color Emoji.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_ascii_symbols_and_emoji() {
        let mut atlas = GlyphAtlas::new("Monaco", 13.0, 2.0);
        let m = atlas.metrics();
        assert!(m.cell_w > 0.0);
        assert!(m.cell_h > 0.0);

        let g_m = atlas
            .get_or_insert(GlyphKey {
                ch: 'M',
                bold: false,
                italic: false,
            })
            .expect("M should rasterize");
        assert!(g_m.size_px[0] > 0.0);
        assert!(!g_m.is_color);

        for ch in ['č', '●', '⏺'] {
            let g = atlas
                .get_or_insert(GlyphKey {
                    ch,
                    bold: false,
                    italic: false,
                })
                .expect("symbol glyph should rasterize");
            assert!(g.size_px[0] > 0.0);
        }

        for emoji in ['🚀', '🔔'] {
            let g_emoji = atlas
                .get_or_insert(GlyphKey {
                    ch: emoji,
                    bold: false,
                    italic: false,
                })
                .expect("emoji should rasterize");
            assert!(g_emoji.size_px[0] > 0.0);
            assert!(g_emoji.is_color);
        }

        let space = atlas.get_or_insert(GlyphKey {
            ch: ' ',
            bold: false,
            italic: false,
        });
        assert!(space.is_none());

        let uploads = atlas.take_uploads();
        assert_eq!(uploads.len(), 6);
        for upload in &uploads {
            assert!(upload.rgba.iter().any(|&b| b != 0));
        }
        // Monochrome glyphs are drawn on black for font smoothing; none of it may leak as opaque.
        let m_px = uploads.first().expect("M upload").rgba.as_chunks::<4>().0;
        assert!(m_px.iter().all(|[r, g, b, a]| r == a && g == a && b == a));
        assert!(m_px.iter().any(|[.., a]| *a == 0));

        // Repeated lookup should hit cache and produce no new uploads.
        assert!(
            atlas
                .get_or_insert(GlyphKey {
                    ch: 'M',
                    bold: false,
                    italic: false,
                })
                .is_some()
        );
        assert!(atlas.take_uploads().is_empty());
    }

    #[test]
    fn text_presentation_symbols_stay_monochrome_with_sf_mono() {
        let mut atlas = GlyphAtlas::new("SF Mono", 14.0, 2.0);
        let glyph = |atlas: &mut GlyphAtlas, ch| {
            atlas.get_or_insert(GlyphKey {
                ch,
                bold: false,
                italic: false,
            })
        };
        // `⏺` starts a common zsh prompt; it must take the prompt's color, not the emoji's.
        assert!(
            !glyph(&mut atlas, '⏺')
                .expect("dot should rasterize")
                .is_color
        );
        assert!(
            glyph(&mut atlas, '🚀')
                .expect("emoji should rasterize")
                .is_color
        );
    }

    #[test]
    fn set_font_resets_atlas_only_on_change() {
        let mut atlas = GlyphAtlas::new("Monaco", 13.0, 2.0);
        assert!(!atlas.take_needs_clear());

        atlas.set_font("Monaco", 13.0, 2.0);
        assert!(!atlas.take_needs_clear());

        assert!(
            atlas
                .get_or_insert(GlyphKey {
                    ch: 'M',
                    bold: true,
                    italic: true,
                })
                .is_some()
        );
        atlas.set_font("Monaco", 16.0, 2.0);
        assert!(atlas.take_needs_clear());
        assert!(atlas.take_uploads().is_empty());

        atlas.set_font("Menlo", 16.0, 2.0);
        assert!(atlas.take_needs_clear());
    }

    #[test]
    fn glyph_baselines_align_consistently() {
        for family in ["Monaco", "Menlo", "SF Mono"] {
            for scale in [1.0_f32, 2.0_f32] {
                let mut atlas = GlyphAtlas::new(family, 15.0, scale);
                let mut bottoms = Vec::new();
                for ch in ['h', 't', 'u', 'b', 'n', 'o', 'k', 'w', 'r', 's'] {
                    let glyph = atlas
                        .get_or_insert(GlyphKey {
                            ch,
                            bold: false,
                            italic: false,
                        })
                        .expect("ASCII glyph should rasterize");
                    assert_eq!(glyph.offset_px[0].fract(), 0.0);
                    assert_eq!(glyph.offset_px[1].fract(), 0.0);

                    let uploads = atlas.take_uploads();
                    let upload = uploads.first().expect("fresh glyph upload");
                    let row_stride = (upload.width * 4) as usize;
                    let bottom_row = upload
                        .rgba
                        .chunks_exact(row_stride)
                        .enumerate()
                        .filter_map(|(r, row)| {
                            row.as_chunks::<4>()
                                .0
                                .iter()
                                .any(|px| px[3] > 0)
                                .then_some(r as i32)
                        })
                        .max()
                        .expect("glyph should have visible pixels");
                    bottoms.push(glyph.offset_px[1] as i32 + bottom_row);
                }

                let min_b = *bottoms.iter().min().expect("non-empty bottoms");
                let max_b = *bottoms.iter().max().expect("non-empty bottoms");
                assert!(
                    max_b - min_b <= 1,
                    "{family} @ scale {scale}: uneven baseline bottoms {bottoms:?}"
                );
            }
        }
    }

    #[test]
    fn full_atlas_skips_rasterize_and_resets_on_begin_frame() {
        let mut atlas = GlyphAtlas::new("Monaco", 15.0, 2.0);
        // Simulate a nearly exhausted atlas near the bottom-right corner.
        atlas.cursor_x = ATLAS_SIZE;
        atlas.cursor_y = ATLAS_SIZE - 4;
        atlas.shelf_h = 4;

        let key = GlyphKey {
            ch: 'W',
            bold: false,
            italic: false,
        };
        assert!(atlas.get_or_insert(key).is_none());
        assert!(atlas.is_full());
        assert!(atlas.take_uploads().is_empty());
        assert!(!atlas.take_needs_clear());

        atlas.begin_frame();
        assert!(!atlas.is_full());
        assert!(atlas.take_needs_clear());
        assert!(atlas.get_or_insert(key).is_some());
        assert!(!atlas.take_uploads().is_empty());
    }
}
