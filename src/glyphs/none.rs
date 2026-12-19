//! Rasterizer for platforms without a native backend yet: no font loads, so the atlas yields no
//! glyphs and cells use estimated metrics.
// shortcut: draws no text at all; replace with a DirectWrite backend for the Windows port.

use super::{CellMetrics, GlyphKey};

pub(super) struct Fonts;

/// Uninhabited: `Fonts::resolve` never produces a glyph.
pub(super) enum Glyph {}

impl Fonts {
    pub(super) fn new(_font_family: &str, px_size: f64) -> (Self, CellMetrics) {
        (Self, CellMetrics::estimate(px_size))
    }

    pub(super) fn resolve(&self, _key: GlyphKey) -> Option<(Glyph, [f64; 4])> {
        None
    }
}

impl Glyph {
    pub(super) fn is_color(&self) -> bool {
        match *self {}
    }

    pub(super) fn rasterize(&self, _x: f64, _y: f64, _w: u32, _h: u32) -> Option<Vec<u8>> {
        match *self {}
    }
}
