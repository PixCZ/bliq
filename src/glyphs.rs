//! macOS CoreText + CoreGraphics glyph rasterizer and shelf-packed RGBA8 texture atlas.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use unicode_width::UnicodeWidthChar;

/// Width and height (in pixels) of the square glyph atlas texture.
pub const ATLAS_SIZE: u32 = 2048;

const PAD: u32 = 2;
const MAX_GLYPH_DIM: u32 = 256;
const MIN_FONT_PX: f32 = 8.0;
/// Base font whose fallback cascade draws text-presentation symbols monochrome.
const MONOCHROME_FALLBACK: &str = "Menlo";

const K_CT_FONT_TRAIT_ITALIC: u32 = 1 << 0;
const K_CT_FONT_TRAIT_BOLD: u32 = 1 << 1;
const K_CT_FONT_TRAIT_COLOR_GLYPHS: u32 = 1 << 13;
const K_CT_FONT_ORIENTATION_DEFAULT: u32 = 0;

// kCGImageAlphaPremultipliedLast (1) | kCGBitmapByteOrder32Big (4 << 12)
const K_CG_BITMAP_RGBA8_PREMUL: u32 = 0x4001;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithCharacters(
        alloc: *const c_void,
        chars: *const u16,
        num_chars: isize,
    ) -> *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *const c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextSetAllowsAntialiasing(c: *mut c_void, allows_antialiasing: bool);
    fn CGContextSetShouldAntialias(c: *mut c_void, should_antialias: bool);
    fn CGContextSetAllowsFontSmoothing(c: *mut c_void, allows_font_smoothing: bool);
    fn CGContextSetShouldSmoothFonts(c: *mut c_void, should_smooth_fonts: bool);
    fn CGContextFillRect(c: *mut c_void, rect: CGRect);
    fn CGContextSetRGBFillColor(c: *mut c_void, red: f64, green: f64, blue: f64, alpha: f64);
}

#[link(name = "CoreText", kind = "framework")]
unsafe extern "C" {
    fn CTFontCreateWithName(name: *const c_void, size: f64, matrix: *const c_void)
    -> *const c_void;
    fn CTFontCreateCopyWithSymbolicTraits(
        font: *const c_void,
        size: f64,
        matrix: *const c_void,
        sym_trait_value: u32,
        sym_trait_mask: u32,
    ) -> *const c_void;
    fn CTFontCreateForString(
        current_font: *const c_void,
        string: *const c_void,
        range: CFRange,
    ) -> *const c_void;
    fn CTFontGetSymbolicTraits(font: *const c_void) -> u32;
    fn CTFontGetGlyphsForCharacters(
        font: *const c_void,
        characters: *const u16,
        glyphs: *mut u16,
        count: isize,
    ) -> bool;
    fn CTFontGetAscent(font: *const c_void) -> f64;
    fn CTFontGetDescent(font: *const c_void) -> f64;
    fn CTFontGetLeading(font: *const c_void) -> f64;
    fn CTFontGetBoundingRectsForGlyphs(
        font: *const c_void,
        orientation: u32,
        glyphs: *const u16,
        bounding_rects: *mut CGRect,
        count: isize,
    ) -> CGRect;
    fn CTFontGetAdvancesForGlyphs(
        font: *const c_void,
        orientation: u32,
        glyphs: *const u16,
        advances: *mut CGSize,
        count: isize,
    ) -> f64;
    fn CTFontDrawGlyphs(
        font: *const c_void,
        glyphs: *const u16,
        positions: *const CGPoint,
        count: usize,
        context: *mut c_void,
    );
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CFRange {
    location: isize,
    length: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

/// Owned CoreFoundation / CoreText / CoreGraphics object released on drop.
struct CtFontHandle(NonNull<c_void>);

impl CtFontHandle {
    /// Wraps a newly created (`+1` retained) CF object pointer.
    fn from_owned(ptr: *const c_void) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(Self)
    }

    fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }

    fn as_mut_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    fn retain(&self) -> Option<Self> {
        // SAFETY: `self.0` is a valid non-null CoreFoundation object reference.
        let retained = unsafe { CFRetain(self.as_ptr()) };
        Self::from_owned(retained)
    }
}

impl Drop for CtFontHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live retained CoreFoundation object owned by this wrapper.
        unsafe { CFRelease(self.as_ptr()) };
    }
}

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

struct FontVariants {
    regular: Option<CtFontHandle>,
    bold: Option<CtFontHandle>,
    italic: Option<CtFontHandle>,
    bold_italic: Option<CtFontHandle>,
}

/// CPU-side glyph rasterizer and shelf-packed `2048x2048` RGBA8 atlas.
pub struct GlyphAtlas {
    font_family: String,
    font_size_pt: f32,
    scale_factor: f32,
    fonts: FontVariants,
    metrics: CellMetrics,
    cache: HashMap<GlyphKey, Option<AtlasGlyph>>,
    uploads: Vec<AtlasUpload>,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
    needs_clear: bool,
    atlas_full: bool,
}

impl GlyphAtlas {
    /// Creates a new glyph atlas configured for `font_family` and `font_size_pt` at `scale_factor`.
    pub fn new(font_family: &str, font_size_pt: f32, scale_factor: f32) -> Self {
        let (fonts, metrics) = build_fonts_and_metrics(font_family, font_size_pt, scale_factor);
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
        let (fonts, metrics) = build_fonts_and_metrics(font_family, font_size_pt, scale_factor);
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

        let base = match (key.bold, key.italic) {
            (false, false) => self.fonts.regular.as_ref(),
            (true, false) => self.fonts.bold.as_ref(),
            (false, true) => self.fonts.italic.as_ref(),
            (true, true) => self.fonts.bold_italic.as_ref(),
        }?;

        let mut utf16 = [0u16; 2];
        let encoded = key.ch.encode_utf16(&mut utf16);
        let Some((mut resolved, mut glyph)) = resolve_glyph(base, encoded) else {
            self.cache.insert(key, None);
            return None;
        };
        let mut is_color = is_color_font(&resolved);
        // The system monospaced font (`SF Mono`) cascades narrow text-presentation symbols such as
        // `⏺` to Apple Color Emoji; Menlo's cascade draws them monochrome in the cell's color.
        if is_color && key.ch.width() == Some(1) {
            let px_size = f64::from((self.font_size_pt * self.scale_factor).max(MIN_FONT_PX));
            if let Some((mono, mono_glyph)) = create_ct_font(MONOCHROME_FALLBACK, px_size)
                .and_then(|menlo| resolve_glyph(&menlo, encoded))
                .filter(|(font, _)| !is_color_font(font))
            {
                (resolved, glyph, is_color) = (mono, mono_glyph, false);
            }
        }

        let mut bbox = CGRect::default();
        // SAFETY: `resolved` is valid and `&glyph` / `&mut bbox` point to single valid elements.
        unsafe {
            CTFontGetBoundingRectsForGlyphs(
                resolved.as_ptr(),
                K_CT_FONT_ORIENTATION_DEFAULT,
                &glyph,
                &mut bbox,
                1,
            );
        }
        if bbox.size.width <= 0.0 || bbox.size.height <= 0.0 {
            self.cache.insert(key, None);
            return None;
        }

        let x0 = bbox.origin.x.floor();
        let y0 = bbox.origin.y.floor();
        let x1 = (bbox.origin.x + bbox.size.width).ceil();
        let y1 = (bbox.origin.y + bbox.size.height).ceil();

        let max_inner = f64::from(MAX_GLYPH_DIM - PAD * 2);
        let w = ((x1 - x0).clamp(1.0, max_inner) as u32) + PAD * 2;
        let h = ((y1 - y0).clamp(1.0, max_inner) as u32) + PAD * 2;

        if !self.can_alloc_shelf(w, h) {
            self.atlas_full = true;
            return None;
        }

        let rgba = rasterize_glyph(&resolved, glyph, x0, y0, w, h, is_color)?;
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
            is_color,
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

fn cf_string_from_utf16(chars: &[u16]) -> Option<CtFontHandle> {
    // SAFETY: `chars` is a valid slice of UTF-16 code units with length `chars.len()`.
    let ptr =
        unsafe { CFStringCreateWithCharacters(ptr::null(), chars.as_ptr(), chars.len() as isize) };
    CtFontHandle::from_owned(ptr)
}

fn derive_variant(base: &CtFontHandle, traits: u32) -> Option<CtFontHandle> {
    let mask = K_CT_FONT_TRAIT_BOLD | K_CT_FONT_TRAIT_ITALIC;
    // SAFETY: `base` is a valid `CTFontRef`; null matrix keeps default font transform.
    let copy = unsafe {
        CTFontCreateCopyWithSymbolicTraits(base.as_ptr(), 0.0, ptr::null(), traits, mask)
    };
    CtFontHandle::from_owned(copy).or_else(|| base.retain())
}

/// Maps friendly `"SF Mono*"` aliases to Apple's hidden system monospace font PostScript names.
pub fn resolve_coretext_font_name(name: &str) -> &str {
    match name.trim() {
        "SF Mono" | "SF Mono Regular" => ".AppleSystemUIFontMonospaced-Regular",
        "SF Mono Light" => ".AppleSystemUIFontMonospaced-Light",
        "SF Mono Medium" => ".AppleSystemUIFontMonospaced-Medium",
        "SF Mono Semibold" => ".AppleSystemUIFontMonospaced-Semibold",
        "SF Mono Bold" => ".AppleSystemUIFontMonospaced-Bold",
        other => other,
    }
}

/// Resolves the font in `base`'s fallback cascade that covers `utf16`, with its glyph id.
fn resolve_glyph(base: &CtFontHandle, utf16: &[u16]) -> Option<(CtFontHandle, u16)> {
    let mut glyphs = [0u16; 2];
    if utf16.len() > glyphs.len() {
        return None;
    }
    let len = utf16.len() as isize;
    let cf_str = cf_string_from_utf16(utf16)?;
    // SAFETY: `base` and `cf_str` are valid retained CF objects and `range` spans `cf_str`.
    let resolved = CtFontHandle::from_owned(unsafe {
        CTFontCreateForString(
            base.as_ptr(),
            cf_str.as_ptr(),
            CFRange {
                location: 0,
                length: len,
            },
        )
    })?;

    // SAFETY: `resolved` is valid, `utf16` has `len` elements, and `glyphs` has capacity 2 >= `len`.
    let found = unsafe {
        CTFontGetGlyphsForCharacters(resolved.as_ptr(), utf16.as_ptr(), glyphs.as_mut_ptr(), len)
    };
    let [glyph, _] = glyphs;
    (found && glyph != 0).then_some((resolved, glyph))
}

fn is_color_font(font: &CtFontHandle) -> bool {
    // SAFETY: `font` is a valid `CTFontRef`.
    (unsafe { CTFontGetSymbolicTraits(font.as_ptr()) } & K_CT_FONT_TRAIT_COLOR_GLYPHS) != 0
}

fn create_ct_font(name: &str, px_size: f64) -> Option<CtFontHandle> {
    let resolved = resolve_coretext_font_name(name);
    let utf16: Vec<u16> = resolved.encode_utf16().collect();
    let cf_name = cf_string_from_utf16(&utf16)?;
    // SAFETY: `cf_name` is a valid `CFStringRef`; null matrix uses identity.
    CtFontHandle::from_owned(unsafe {
        CTFontCreateWithName(cf_name.as_ptr(), px_size, ptr::null())
    })
}

fn build_fonts_and_metrics(
    font_family: &str,
    font_size_pt: f32,
    scale_factor: f32,
) -> (FontVariants, CellMetrics) {
    let px_size = f64::from((font_size_pt * scale_factor).max(MIN_FONT_PX));
    let requested = font_family.trim();
    let regular = if requested.is_empty() {
        create_ct_font("Monaco", px_size)
    } else {
        create_ct_font(requested, px_size).or_else(|| create_ct_font("Monaco", px_size))
    };

    let (bold, italic, bold_italic, metrics) = if let Some(ref reg) = regular {
        let bold = derive_variant(reg, K_CT_FONT_TRAIT_BOLD);
        let italic = derive_variant(reg, K_CT_FONT_TRAIT_ITALIC);
        let bold_italic = derive_variant(reg, K_CT_FONT_TRAIT_BOLD | K_CT_FONT_TRAIT_ITALIC);
        let metrics = measure_metrics(reg, px_size);
        (bold, italic, bold_italic, metrics)
    } else {
        let fallback = CellMetrics {
            cell_w: (px_size * 0.6).ceil().max(1.0) as f32,
            cell_h: px_size.ceil().max(1.0) as f32,
            baseline: (px_size * 0.8).ceil() as f32,
        };
        (None, None, None, fallback)
    };

    (
        FontVariants {
            regular,
            bold,
            italic,
            bold_italic,
        },
        metrics,
    )
}

fn measure_metrics(regular: &CtFontHandle, px_size: f64) -> CellMetrics {
    let m_char = b'M' as u16;
    let mut m_glyph: u16 = 0;
    // SAFETY: `regular` is valid and `m_char` / `m_glyph` are single valid elements.
    let has_m = unsafe { CTFontGetGlyphsForCharacters(regular.as_ptr(), &m_char, &mut m_glyph, 1) };

    let cell_w = if has_m && m_glyph != 0 {
        // SAFETY: `regular` is valid and `&m_glyph` points to a single valid `CGGlyph`.
        unsafe {
            CTFontGetAdvancesForGlyphs(
                regular.as_ptr(),
                K_CT_FONT_ORIENTATION_DEFAULT,
                &m_glyph,
                ptr::null_mut(),
                1,
            )
        }
    } else {
        px_size * 0.6
    };

    // SAFETY: `regular` is a valid `CTFontRef`.
    let (ascent, descent, leading) = unsafe {
        (
            CTFontGetAscent(regular.as_ptr()),
            CTFontGetDescent(regular.as_ptr()),
            CTFontGetLeading(regular.as_ptr()),
        )
    };

    CellMetrics {
        cell_w: cell_w.ceil().max(1.0) as f32,
        cell_h: (ascent + descent + leading).ceil().max(1.0) as f32,
        baseline: ascent.ceil() as f32,
    }
}

fn rasterize_glyph(
    font: &CtFontHandle,
    glyph: u16,
    origin_x: f64,
    origin_y: f64,
    w: u32,
    h: u32,
    is_color: bool,
) -> Option<Vec<u8>> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    // SAFETY: `CGColorSpaceCreateDeviceRGB` takes no arguments and returns a +1 retained object.
    let color_space = CtFontHandle::from_owned(unsafe { CGColorSpaceCreateDeviceRGB() })?;

    {
        // SAFETY: `rgba` is `w * h * 4` bytes, outliving `ctx` which is dropped at end of block.
        let ctx = CtFontHandle::from_owned(unsafe {
            CGBitmapContextCreate(
                rgba.as_mut_ptr().cast::<c_void>(),
                w as usize,
                h as usize,
                8,
                (w * 4) as usize,
                color_space.as_ptr(),
                K_CG_BITMAP_RGBA8_PREMUL,
            )
        })?;

        let pos = CGPoint {
            x: f64::from(PAD) - origin_x,
            y: f64::from(PAD) - origin_y,
        };
        // SAFETY: `ctx` and `font` are valid CoreGraphics/CoreText objects and `&glyph`/`&pos` have length 1.
        unsafe {
            CGContextSetAllowsAntialiasing(ctx.as_mut_ptr(), true);
            CGContextSetShouldAntialias(ctx.as_mut_ptr(), true);
            // Font smoothing (System Settings "Use font smoothing") thickens stems the way
            // Terminal.app draws them, but CoreGraphics only applies it over an opaque background.
            let smooth = !is_color;
            CGContextSetAllowsFontSmoothing(ctx.as_mut_ptr(), smooth);
            CGContextSetShouldSmoothFonts(ctx.as_mut_ptr(), smooth);
            if smooth {
                CGContextSetRGBFillColor(ctx.as_mut_ptr(), 0.0, 0.0, 0.0, 1.0);
                let size = CGSize {
                    width: f64::from(w),
                    height: f64::from(h),
                };
                CGContextFillRect(
                    ctx.as_mut_ptr(),
                    CGRect {
                        origin: CGPoint::default(),
                        size,
                    },
                );
            }
            CGContextSetRGBFillColor(ctx.as_mut_ptr(), 1.0, 1.0, 1.0, 1.0);
            CTFontDrawGlyphs(font.as_ptr(), &glyph, &pos, 1, ctx.as_mut_ptr());
        }
    }

    if !is_color {
        // White on black: brightness is the coverage, stored as premultiplied white.
        for [r, g, b, a] in rgba.as_chunks_mut::<4>().0 {
            let coverage = (*r).max(*g).max(*b);
            (*r, *g, *b, *a) = (coverage, coverage, coverage, coverage);
        }
    }

    Some(rgba)
}

#[cfg(test)]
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
