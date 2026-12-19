//! macOS CoreText + CoreGraphics glyph rasterizer behind the atlas in `glyphs/mod.rs`.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use unicode_width::UnicodeWidthChar;

use super::{CellMetrics, GlyphKey, PAD};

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

/// The configured family with derived bold/italic variants at one pixel size.
pub(super) struct Fonts {
    regular: Option<CtFontHandle>,
    bold: Option<CtFontHandle>,
    italic: Option<CtFontHandle>,
    bold_italic: Option<CtFontHandle>,
    px_size: f64,
}

/// A glyph resolved through the fallback cascade, ready to rasterize.
pub(super) struct Glyph {
    font: CtFontHandle,
    id: u16,
    is_color: bool,
}

impl Fonts {
    /// Loads `font_family` (falling back to Monaco) at `px_size` with its cell metrics.
    pub(super) fn new(font_family: &str, px_size: f64) -> (Self, CellMetrics) {
        build_fonts_and_metrics(font_family, px_size)
    }

    /// Resolves `key` through the fallback cascade with its ink box `[x, y, w, h]` (y up).
    pub(super) fn resolve(&self, key: GlyphKey) -> Option<(Glyph, [f64; 4])> {
        let base = match (key.bold, key.italic) {
            (false, false) => self.regular.as_ref(),
            (true, false) => self.bold.as_ref(),
            (false, true) => self.italic.as_ref(),
            (true, true) => self.bold_italic.as_ref(),
        }?;

        let mut utf16 = [0u16; 2];
        let encoded = key.ch.encode_utf16(&mut utf16);
        let (mut resolved, mut glyph) = resolve_glyph(base, encoded)?;
        let mut is_color = is_color_font(&resolved);
        // The system monospaced font (`SF Mono`) cascades narrow text-presentation symbols such as
        // `⏺` to Apple Color Emoji; Menlo's cascade draws them monochrome in the cell's color.
        if is_color
            && key.ch.width() == Some(1)
            && let Some((mono, mono_glyph)) = create_ct_font(MONOCHROME_FALLBACK, self.px_size)
                .and_then(|menlo| resolve_glyph(&menlo, encoded))
                .filter(|(font, _)| !is_color_font(font))
        {
            (resolved, glyph, is_color) = (mono, mono_glyph, false);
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
        let ink = [
            bbox.origin.x,
            bbox.origin.y,
            bbox.size.width,
            bbox.size.height,
        ];
        Some((
            Glyph {
                font: resolved,
                id: glyph,
                is_color,
            },
            ink,
        ))
    }
}

impl Glyph {
    pub(super) fn is_color(&self) -> bool {
        self.is_color
    }

    /// Draws the glyph into a `w`x`h` premultiplied RGBA8 bitmap whose ink box starts at
    /// (`origin_x`, `origin_y`) inside the `PAD` border.
    pub(super) fn rasterize(
        &self,
        origin_x: f64,
        origin_y: f64,
        w: u32,
        h: u32,
    ) -> Option<Vec<u8>> {
        rasterize_glyph(&self.font, self.id, origin_x, origin_y, w, h, self.is_color)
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

fn build_fonts_and_metrics(font_family: &str, px_size: f64) -> (Fonts, CellMetrics) {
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
        (None, None, None, CellMetrics::estimate(px_size))
    };

    (
        Fonts {
            regular,
            bold,
            italic,
            bold_italic,
            px_size,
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
