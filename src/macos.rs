//! macOS Quake-style drop-down window controller built on AppKit via `objc2`.

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{
    AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertStyle, NSApp,
    NSApplicationActivationOptions, NSApplicationActivationPolicy, NSBitmapImageRep,
    NSDeviceRGBColorSpace, NSEvent, NSFloatingWindowLevel, NSFont, NSFontManager, NSFontPanel,
    NSFontTraitMask, NSFontWeightRegular, NSGraphicsContext, NSImage, NSImageSymbolConfiguration,
    NSMenu, NSModalResponse, NSNormalWindowLevel, NSPasteboard, NSPasteboardTypeString,
    NSPopUpMenuWindowLevel, NSRunningApplication, NSScreen, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CFType};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowBounds, kCGWindowLayer,
};
use objc2_foundation::{
    NSArray, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLBookmarkCreationOptions, NSURLPathKey,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tray_icon::menu::ContextMenu;

use crate::terminal::MouseRescueChoice;

const MIN_HEIGHT_RATIO: f32 = 0.15;
const MAX_HEIGHT_RATIO: f32 = 1.0;
const MIN_WINDOW_HEIGHT: f64 = 120.0;
const FRAME_EPSILON: f64 = 0.5;
const IPC_DEBOUNCE_WINDOW: Duration = Duration::from_millis(450);
/// Share of the screen's visible area used the first time window mode opens.
const WINDOWED_SIZE_RATIO: f64 = 0.7;
/// SF Symbol shown before a menu item, keyed by its title (relabelled items have one per label).
const MENU_SYMBOLS: &[(&str, &str)] = &[
    ("Copy", "doc.on.doc"),
    ("Paste", "doc.on.clipboard"),
    ("Paste Selection", "text.insert"),
    ("Clear Scrollback", "eraser"),
    ("Find…", "magnifyingglass"),
    ("New Tab", "plus.square.on.square"),
    ("Split Pane", "rectangle.split.2x1"),
    ("Close Pane", "xmark.rectangle"),
    ("Close Tab", "xmark.square"),
    ("Increase Font Size", "plus.magnifyingglass"),
    ("Decrease Font Size", "minus.magnifyingglass"),
    ("Reset Font Size", "1.magnifyingglass"),
    ("Show as Window", "macwindow"),
    ("Show as Drop-Down", "rectangle.tophalf.inset.filled"),
    ("Settings…", "gearshape"),
    ("Toggle Terminal", "terminal"),
    ("Quit bliq", "power"),
];
/// `NSMenuItemImageVisibilityVisible` (`NSInteger`, macOS 27+).
const MENU_ITEM_IMAGE_VISIBILITY_VISIBLE: isize = 1;
/// Point size used when baking SF Symbols for menu items; AppKit ignores `symbolConfiguration`
/// on bare SF Symbol `NSImage`s inside `NSMenu` and draws them at the small menu font size.
const MENU_ICON_POINT_SIZE: f64 = 17.0;
/// Fixed icon canvas width so every menu item's title starts at the exact same horizontal offset.
const MENU_ICON_WIDTH: f64 = 22.0;
/// Tallest menu icon height that fits macOS's natural menu row height without stretching it.
const MENU_ICON_HEIGHT: f64 = 18.0;
/// Backing scale factor used when baking template bitmaps so icons stay crisp on Retina.
const MENU_ICON_RETINA_SCALE: f64 = 2.0;
/// Finder alias the Homebrew caveat (`packaging/homebrew/bliq.rb`) tells users to create.
const APPLICATIONS_ALIAS: &str = "/Applications/bliq";

/// Origin of a Quake window toggle request used to deduplicate dual F12 triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleSource {
    Hotkey,
    Ipc,
    Ui,
}

thread_local! {
    static QUAKE_WINDOW: OnceCell<MacQuakeWindow> = const { OnceCell::new() };
    static FONT_PANEL_TARGET: OnceCell<Retained<FontPanelTarget>> = const { OnceCell::new() };
    static MENU_ICONS: OnceCell<Vec<(&'static str, Retained<NSImage>)>> = const { OnceCell::new() };
}

type FontChangeCallback = Box<dyn Fn(String, f32)>;

#[derive(Default)]
struct FontPanelIvars {
    on_change: RefCell<Option<FontChangeCallback>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = FontPanelIvars]
    struct FontPanelTarget;

    impl FontPanelTarget {
        #[unsafe(method(changeFont:))]
        fn change_font(&self, _sender: Option<&AnyObject>) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let fm = NSFontManager::sharedFontManager(mtm);
            let Some(base) = fm
                .selectedFont()
                .or_else(|| NSFont::userFixedPitchFontOfSize(15.0))
            else {
                return;
            };
            let converted = fm.convertFont(&base);
            fm.setSelectedFont_isMultiple(&converted, false);
            let family = converted.fontName().to_string();
            let size = (converted.pointSize() as f32).clamp(8.0, 36.0);
            if let Ok(slot) = self.ivars().on_change.try_borrow()
                && let Some(cb) = slot.as_ref()
            {
                cb(family, size);
            }
        }
    }
);

#[repr(C)]
struct DispatchQueueOpaque {
    _private: [u8; 0],
}

unsafe extern "C" {
    #[link_name = "_dispatch_main_q"]
    static DISPATCH_MAIN_Q: DispatchQueueOpaque;

    fn dispatch_async_f(
        queue: *const DispatchQueueOpaque,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

extern "C" fn run_boxed_closure(ctx: *mut c_void) {
    // SAFETY: `ctx` was created with `Box::into_raw` inside `dispatch_main` and is
    // reclaimed exactly once here on the GCD main queue.
    let task = unsafe { Box::from_raw(ctx.cast::<Box<dyn FnOnce() + Send>>()) };
    task();
}

/// Dispatches `f` asynchronously onto the macOS AppKit main queue (`dispatch_get_main_queue`).
pub fn dispatch_main<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    if MainThreadMarker::new().is_some() {
        f();
        return;
    }
    let boxed: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    let ptr = Box::into_raw(boxed).cast::<c_void>();
    // SAFETY: `_dispatch_main_q` is a valid static libSystem GCD queue and `ptr`
    // transfers ownership of `boxed` to `run_boxed_closure`.
    unsafe {
        dispatch_async_f(&raw const DISPATCH_MAIN_Q, ptr, run_boxed_closure);
    }
}

/// Initializes the main-thread `MacQuakeWindow` singleton from any `HasWindowHandle`.
pub fn init_from_window(window: &impl HasWindowHandle, height_ratio: f32) -> bool {
    let Some(win) = MacQuakeWindow::from_window(window, height_ratio) else {
        return false;
    };
    QUAKE_WINDOW.with(|slot| slot.set(win).is_ok())
}

/// Bakes `symbol` centered inside a uniform `MENU_ICON_WIDTH`×`MENU_ICON_HEIGHT` 2x Retina
/// template `NSImage` so `NSMenu` honors the larger size and aligns every title vertically.
fn render_menu_symbol(symbol: &str) -> Option<Retained<NSImage>> {
    let raw = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(symbol),
        None,
    )?;
    // SAFETY: `NSFontWeightRegular` is an immutable AppKit constant initialized before `main`.
    let weight = unsafe { NSFontWeightRegular };
    let config =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(MENU_ICON_POINT_SIZE, weight);
    let styled = raw.imageWithSymbolConfiguration(&config).unwrap_or(raw);
    let src = styled.size();
    if src.width <= 0.0 || src.height <= 0.0 {
        return Some(styled);
    }

    let canvas = NSSize::new(MENU_ICON_WIDTH, MENU_ICON_HEIGHT);
    let fit = (MENU_ICON_WIDTH / src.width)
        .min(MENU_ICON_HEIGHT / src.height)
        .min(1.0);
    let snap = |v: f64| (v * MENU_ICON_RETINA_SCALE).round() / MENU_ICON_RETINA_SCALE;
    let draw_w = snap(src.width * fit);
    let draw_h = snap(src.height * fit);
    let dst = NSRect::new(
        NSPoint::new(
            snap((MENU_ICON_WIDTH - draw_w) * 0.5),
            snap((MENU_ICON_HEIGHT - draw_h) * 0.5),
        ),
        NSSize::new(draw_w, draw_h),
    );

    let px_w = (MENU_ICON_WIDTH * MENU_ICON_RETINA_SCALE) as isize;
    let px_h = (MENU_ICON_HEIGHT * MENU_ICON_RETINA_SCALE) as isize;
    // SAFETY: `NSDeviceRGBColorSpace` is an immutable AppKit constant initialized before `main`.
    let color_space = unsafe { NSDeviceRGBColorSpace };
    // SAFETY: Null `planes` tells AppKit to allocate and own the RGBA8 bitmap backing store.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            px_w,
            px_h,
            8,
            4,
            true,
            false,
            color_space,
            0,
            0,
        )
    }?;
    rep.setSize(canvas);
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&ctx));
    styled.drawInRect(dst);
    NSGraphicsContext::restoreGraphicsState_class();

    let baked = NSImage::initWithSize(NSImage::alloc(), canvas);
    baked.addRepresentation(&rep);
    baked.setTemplate(true);
    Some(baked)
}

/// Sets the `MENU_SYMBOLS` icon of every item in `menu` from its current title. `muda` only
/// offers bitmap icons or legacy `imageNamed:` ones; baked template SF Symbols follow dark mode
/// and highlight. On macOS 27+, `preferredImageVisibility` must be set to `Visible` or AppKit
/// hides item images by default.
pub fn set_menu_symbols(menu: &tray_icon::menu::Menu) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    // SAFETY: `ns_menu` returns the `NSMenu` owned by `menu`, which outlives this call; it is
    // only touched here on the AppKit main thread.
    let Some(ns_menu) = (unsafe { menu.ns_menu().cast::<NSMenu>().as_ref() }) else {
        return;
    };
    MENU_ICONS.with(|slot| {
        let icons = slot.get_or_init(|| {
            MENU_SYMBOLS
                .iter()
                .filter_map(|&(label, symbol)| Some((label, render_menu_symbol(symbol)?)))
                .collect()
        });
        for item in ns_menu.itemArray().iter() {
            let title = item.title().to_string();
            let image = icons
                .iter()
                .find(|(label, _)| *label == title)
                .map(|(_, image)| image.as_ref());
            item.setImage(image);
            if image.is_some() && item.respondsToSelector(sel!(setPreferredImageVisibility:)) {
                // SAFETY: `respondsToSelector:` confirmed macOS 27+'s
                // `setPreferredImageVisibility:` setter on this `NSMenuItem`;
                // `NSMenuItemImageVisibility` is `NSInteger` (`isize`), and this executes on the
                // AppKit main thread.
                unsafe {
                    let _: () = msg_send![
                        &*item,
                        setPreferredImageVisibility: MENU_ITEM_IMAGE_VISIBILITY_VISIBLE
                    ];
                }
            }
        }
    });
}

/// Shows a native macOS context menu anchored at the current cursor position over our `NSView`.
pub fn show_context_menu(menu: &tray_icon::menu::Menu) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    set_menu_symbols(menu);
    QUAKE_WINDOW.with(|slot| {
        if let Some(win) = slot.get() {
            // SAFETY: `win.ns_view_ptr` points to the live AppKit `NSView` owned by the
            // active `winit::Window`, and this executes on the AppKit main thread.
            unsafe {
                menu.show_context_menu_for_nsview(win.ns_view_ptr, None);
            }
        }
    });
}

/// Reads plain UTF-8 text from the macOS general pasteboard.
pub fn clipboard_get() -> Option<String> {
    MainThreadMarker::new()?;
    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardTypeString` is a valid static AppKit pasteboard type constant.
    let s = pb.stringForType(unsafe { NSPasteboardTypeString })?;
    Some(s.to_string())
}

/// Writes plain UTF-8 text to the macOS general pasteboard.
pub fn clipboard_set(text: &str) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let ns = NSString::from_str(text);
    // SAFETY: `NSPasteboardTypeString` is a valid static AppKit pasteboard type constant.
    pb.setString_forType(&ns, unsafe { NSPasteboardTypeString });
}

/// Returns the current macOS general pasteboard change counter.
pub fn clipboard_change_count() -> isize {
    if MainThreadMarker::new().is_none() {
        return 0;
    }
    NSPasteboard::generalPasteboard().changeCount()
}

/// Shows and focuses the Quake window on the main thread. Returns `true` if visible.
pub fn show() -> bool {
    if MainThreadMarker::new().is_none() {
        return false;
    }
    QUAKE_WINDOW.with(|slot| {
        if let Some(win) = slot.get() {
            win.show();
            true
        } else {
            false
        }
    })
}

/// Configures an auxiliary Settings window to float above the Quake terminal and normal macOS windows,
/// centered on the screen where the cursor currently is.
pub fn configure_settings_window(window_handle: &impl HasWindowHandle) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some((_, window)) = ns_view_and_window_from_handle(window_handle) else {
        return;
    };

    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    window.setHidesOnDeactivate(false);
    window.setLevel(NSFloatingWindowLevel + 1);

    if let Some(screen) = screen_under_cursor(mtm) {
        window.setFrame_display(
            centered_rect(screen.visibleFrame(), window.frame().size),
            true,
        );
    }

    window.makeKeyAndOrderFront(None);
    NSApp(mtm).activate();
}

/// Sets whether an auxiliary window floats above normal windows (`NSFloatingWindowLevel + 1`)
/// or drops to normal level (`NSNormalWindowLevel`) so macOS System Settings can sit in front.
pub fn set_auxiliary_window_floating(window_handle: &impl HasWindowHandle, floating: bool) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some((_, window)) = ns_view_and_window_from_handle(window_handle) else {
        return;
    };
    window.setLevel(if floating {
        NSFloatingWindowLevel + 1
    } else {
        NSNormalWindowLevel
    });
}

/// Brings an already-open auxiliary window to the front and activates the app.
pub fn focus_auxiliary_window(window_handle: &impl HasWindowHandle) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some((_, window)) = ns_view_and_window_from_handle(window_handle) else {
        return;
    };
    window.setLevel(NSFloatingWindowLevel + 1);
    window.makeKeyAndOrderFront(None);
    NSApp(mtm).activate();
}

/// Lists Apple's built-in SF Mono variants followed by all fixed-pitch fonts installed on macOS.
pub fn available_monospace_fonts() -> Vec<String> {
    let mut out = vec![
        "SF Mono".to_owned(),
        "SF Mono Light".to_owned(),
        "SF Mono Medium".to_owned(),
        "SF Mono Semibold".to_owned(),
        "SF Mono Bold".to_owned(),
    ];

    let Some(mtm) = MainThreadMarker::new() else {
        out.push("Monaco".to_owned());
        out.push("Menlo-Regular".to_owned());
        return out;
    };

    let fm = NSFontManager::sharedFontManager(mtm);
    if let Some(names) = fm.availableFontNamesWithTraits(NSFontTraitMask::FixedPitchFontMask) {
        let mut rest: Vec<String> = names
            .iter()
            .map(|s| s.to_string())
            .filter(|name| {
                let lower = name.to_ascii_lowercase();
                !name.starts_with('.') && !lower.contains("italic") && !lower.contains("oblique")
            })
            .collect();
        rest.sort();
        rest.dedup();
        for name in rest {
            if !out.iter().any(|existing| existing == &name) {
                out.push(name);
            }
        }
    }
    out
}

/// Opens the native macOS Font Panel (`NSFontPanel`) pre-selected with `font_family` and `font_size`,
/// invoking `on_change(font_name, point_size)` live whenever the user picks a font or size.
pub fn open_font_panel(
    font_family: &str,
    font_size: f32,
    on_change: impl Fn(String, f32) + 'static,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };

    FONT_PANEL_TARGET.with(|slot| {
        let target = slot.get_or_init(|| {
            let this = FontPanelTarget::alloc(mtm).set_ivars(FontPanelIvars::default());
            // SAFETY: `NSObject::init` is valid on a freshly allocated `FontPanelTarget` with initialized ivars.
            unsafe { msg_send![super(this), init] }
        });

        if let Ok(mut cb_slot) = target.ivars().on_change.try_borrow_mut() {
            *cb_slot = Some(Box::new(on_change));
        }

        let fm = NSFontManager::sharedFontManager(mtm);
        let ns_name = NSString::from_str(crate::glyphs::resolve_coretext_font_name(font_family));
        let pt = f64::from(font_size.clamp(8.0, 36.0));
        if let Some(font) =
            NSFont::fontWithName_size(&ns_name, pt).or_else(|| NSFont::userFixedPitchFontOfSize(pt))
        {
            fm.setSelectedFont_isMultiple(&font, false);
        }

        let any_target: &AnyObject = target.as_super().as_super();
        // SAFETY: `target` is a thread-local `OnceCell`-retained `FontPanelTarget` on the main thread
        // and responds to the Objective-C `changeFont:` selector defined above.
        unsafe {
            fm.setTarget(Some(any_target));
            fm.setAction(sel!(changeFont:));
            fm.orderFrontFontPanel(None);
        }

        let panel = NSFontPanel::sharedFontPanel(mtm);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel.setHidesOnDeactivate(false);
        panel.setLevel(NSFloatingWindowLevel + 2);
        panel.makeKeyAndOrderFront(None);
        NSApp(mtm).activate();
    });
}

/// Closes the shared macOS Font Panel if it has already been created.
pub fn close_font_panel() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if NSFontPanel::sharedFontPanelExists(mtm) {
        NSFontPanel::sharedFontPanel(mtm).orderOut(None);
    }
}

/// Hides the Quake window and restores focus to the previous application.
pub fn hide() {
    if MainThreadMarker::new().is_none() {
        return;
    }
    QUAKE_WINDOW.with(|slot| {
        if let Some(win) = slot.get() {
            win.hide();
        }
    });
}

/// Toggles the Quake window on the main thread and returns its new visibility state.
pub fn toggle() -> bool {
    toggle_from(ToggleSource::Ui)
}

/// Toggles the Quake window while deduplicating IPC requests arriving right after a hotkey toggle.
pub fn toggle_from(source: ToggleSource) -> bool {
    if MainThreadMarker::new().is_none() {
        return false;
    }
    QUAKE_WINDOW.with(|slot| {
        slot.get().is_some_and(|win| {
            match source {
                ToggleSource::Hotkey => {
                    win.last_hotkey_toggle_at.set(Some(Instant::now()));
                    win.toggle();
                }
                ToggleSource::Ipc => {
                    let recently_toggled = win
                        .last_hotkey_toggle_at
                        .get()
                        .is_some_and(|t| t.elapsed() < IPC_DEBOUNCE_WINDOW);
                    if !recently_toggled {
                        win.toggle();
                    }
                }
                ToggleSource::Ui => {
                    win.toggle();
                }
            }
            win.is_visible()
        })
    })
}

/// Switches between the drop-down overlay and an ordinary titled window (e.g. for screen sharing).
pub fn set_windowed(windowed: bool) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    QUAKE_WINDOW.with(|slot| {
        if let Some(win) = slot.get() {
            win.set_windowed(windowed);
        }
    });
}

/// Returns `true` while the terminal is shown as an ordinary window instead of the drop-down.
pub fn is_windowed() -> bool {
    if MainThreadMarker::new().is_none() {
        return false;
    }
    QUAKE_WINDOW.with(|slot| slot.get().is_some_and(|win| win.windowed.get()))
}

/// Updates the fractional screen height used when positioning the Quake window.
pub fn set_height_ratio(height_ratio: f32) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    QUAKE_WINDOW.with(|slot| {
        if let Some(win) = slot.get() {
            win.set_height_ratio(height_ratio);
        }
    });
}

/// Returns `true` when the Quake window is visible on-screen.
pub fn is_visible() -> bool {
    if MainThreadMarker::new().is_none() {
        return true;
    }
    QUAKE_WINDOW.with(|slot| slot.get().is_none_or(MacQuakeWindow::is_visible))
}

/// Returns `true` when the Quake window currently holds keyboard focus.
pub fn is_key_window() -> bool {
    if MainThreadMarker::new().is_none() {
        return false;
    }
    QUAKE_WINDOW.with(|slot| slot.get().is_some_and(MacQuakeWindow::is_key_window))
}

/// Returns elapsed time since the most recent `show()` (or initial presentation).
pub fn elapsed_since_show() -> Option<Duration> {
    MainThreadMarker::new()?;
    QUAKE_WINDOW.with(|slot| {
        slot.get()
            .and_then(|win| win.last_show_at.get().map(|t| t.elapsed()))
    })
}

/// Presents a native `NSAlert` sheet attached to the Quake window asking whether to disable stuck
/// terminal mouse reporting. Returns `false` if no window is available or a sheet is already open.
pub fn show_mouse_rescue_sheet(on_response: impl FnOnce(MouseRescueChoice) + 'static) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    QUAKE_WINDOW.with(|slot| {
        let Some(win) = slot.get() else {
            return false;
        };
        if win.window.attachedSheet().is_some() {
            return false;
        }

        let alert = NSAlert::new(mtm);
        alert.setAlertStyle(NSAlertStyle::Informational);
        alert.setMessageText(&NSString::from_str(
            "Mouse reporting appears to be stuck",
        ));
        alert.setInformativeText(&NSString::from_str(
            "Mouse clicks and scrolling are being sent as escape sequences to the shell, usually because a previous program exited unexpectedly.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Disable Mouse Mode"));
        let keep_btn = alert.addButtonWithTitle(&NSString::from_str("Keep Enabled"));
        keep_btn.setKeyEquivalent(&NSString::from_str("\u{1b}"));

        let callback = Cell::new(Some(on_response));
        let handler = RcBlock::new(move |response: NSModalResponse| {
            let choice = if response == NSAlertFirstButtonReturn {
                MouseRescueChoice::Disable
            } else if response == NSAlertSecondButtonReturn {
                MouseRescueChoice::KeepEnabled
            } else {
                MouseRescueChoice::Cancelled
            };
            if let Some(cb) = callback.take() {
                cb(choice);
            }
        });

        alert.beginSheetModalForWindow_completionHandler(&win.window, Some(&handler));
        true
    })
}

/// Manages the native `NSWindow` for the Quake drop-down overlay on macOS.
///
/// Uses lock-free `Cell`s (and non-panicking `try_borrow_mut` strictly outside AppKit calls)
/// so synchronous AppKit delegate/winit re-entrancy cannot trigger a `RefCell` panic.
pub struct MacQuakeWindow {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    ns_view_ptr: *mut c_void,
    prev_app: RefCell<Option<Retained<NSRunningApplication>>>,
    height_ratio: Cell<f32>,
    visible: Cell<bool>,
    last_show_at: Cell<Option<Instant>>,
    last_hotkey_toggle_at: Cell<Option<Instant>>,
    /// Borderless style mask winit created, restored when leaving window mode.
    quake_style: NSWindowStyleMask,
    windowed: Cell<bool>,
    /// Last window-mode frame, so reopening window mode keeps the user's size and position.
    windowed_frame: Cell<Option<NSRect>>,
}

impl MacQuakeWindow {
    /// Extracts and configures the AppKit `NSWindow` from a window handle.
    pub fn from_window(window_handle: &impl HasWindowHandle, height_ratio: f32) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        NSApp(mtm).setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let (raw_view, window) = ns_view_and_window_from_handle(window_handle)?;

        window.setCollectionBehavior(quake_collection_behavior());
        window.setHidesOnDeactivate(false);
        window.setCanHide(false);
        window.setOpaque(false);
        window.setLevel(NSFloatingWindowLevel);

        let height_ratio = height_ratio.clamp(MIN_HEIGHT_RATIO, MAX_HEIGHT_RATIO);
        position_on_cursor_screen(&window, mtm, height_ratio);

        Some(Self {
            mtm,
            quake_style: window.styleMask(),
            windowed: Cell::new(false),
            windowed_frame: Cell::new(None),
            window,
            ns_view_ptr: raw_view,
            prev_app: RefCell::new(None),
            height_ratio: Cell::new(height_ratio),
            visible: Cell::new(true),
            last_show_at: Cell::new(Some(Instant::now())),
            last_hotkey_toggle_at: Cell::new(None),
        })
    }

    /// Updates the fractional screen height (`0.15..=1.0`) used when positioning the window.
    pub fn set_height_ratio(&self, height_ratio: f32) {
        let clamped = height_ratio.clamp(MIN_HEIGHT_RATIO, MAX_HEIGHT_RATIO);
        self.height_ratio.set(clamped);
        if self.is_visible() && !self.windowed.get() {
            position_on_cursor_screen(&self.window, self.mtm, clamped);
        }
    }

    /// Positions the window on the cursor's screen, activates the app, and focuses the window.
    pub fn show(&self) {
        let app = NSApp(self.mtm);
        if !app.isActive() {
            let current_id = NSRunningApplication::currentApplication().bundleIdentifier();
            let front = NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .filter(|front| current_id.is_none() || front.bundleIdentifier() != current_id);
            if let Ok(mut slot) = self.prev_app.try_borrow_mut() {
                *slot = front;
            }
        }

        // Update state before AppKit calls so any synchronous delegate re-entrancy sees it.
        self.visible.set(true);
        self.last_show_at.set(Some(Instant::now()));

        if self.windowed.get() {
            self.window.makeKeyAndOrderFront(None);
            app.activate();
            return;
        }

        position_on_cursor_screen(&self.window, self.mtm, self.height_ratio.get());

        // Temporarily raise level above full-screen apps/menu bars while grabbing key focus.
        self.window.setLevel(NSPopUpMenuWindowLevel);
        self.window.makeKeyAndOrderFront(None);
        app.activate();
        self.window.setLevel(NSFloatingWindowLevel);
    }

    /// Hides the window and restores focus to the previously active application.
    pub fn hide(&self) {
        self.visible.set(false);
        let prev = self
            .prev_app
            .try_borrow_mut()
            .ok()
            .and_then(|mut slot| slot.take());

        if let Some(sheet) = self.window.attachedSheet() {
            self.window.endSheet(&sheet);
        }
        self.window.orderOut(None);
        // Hiding always ends window mode (after `orderOut`, so the restyle is never on screen),
        // so the next show is the drop-down again.
        self.set_windowed(false);
        if let Some(prev) = prev
            && !prev.isTerminated()
        {
            prev.activateWithOptions(NSApplicationActivationOptions::empty());
        }
    }

    /// Switches between the drop-down overlay and an ordinary titled, resizable window.
    pub fn set_windowed(&self, windowed: bool) {
        if windowed == self.windowed.get() {
            return;
        }
        // Update state before AppKit calls so any synchronous delegate re-entrancy sees it.
        self.windowed.set(windowed);
        let app = NSApp(self.mtm);
        if windowed {
            self.window.setStyleMask(
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Resizable,
            );
            // `FullScreenNone`: the green button zooms instead of entering a fullscreen Space,
            // which the borderless restyle on the way back could not leave cleanly.
            self.window
                .setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
            self.window.setLevel(NSNormalWindowLevel);
            // Regular policy adds bliq to the Dock and Cmd+Tab, so users and screen-sharing
            // pickers (Teams, Zoom) can find the window like any other app's.
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            // The app in front at the last drop-down show is stale once the user works in a window.
            if let Ok(mut slot) = self.prev_app.try_borrow_mut() {
                *slot = None;
            }
            // shortcut: the saved frame is not checked against current displays, so it opens
            // off-screen if its display was unplugged; clamp to `NSScreen` frames if that bites.
            let frame = self.windowed_frame.get().or_else(|| {
                let area = screen_under_cursor(self.mtm)?.visibleFrame();
                let size = NSSize::new(
                    (area.size.width * WINDOWED_SIZE_RATIO).round(),
                    (area.size.height * WINDOWED_SIZE_RATIO).round(),
                );
                Some(centered_rect(area, size))
            });
            if let Some(frame) = frame {
                self.window.setFrame_display(frame, true);
            }
            self.window.makeKeyAndOrderFront(None);
            app.activate();
        } else {
            self.windowed_frame.set(Some(self.window.frame()));
            self.window.setStyleMask(self.quake_style);
            self.window
                .setCollectionBehavior(quake_collection_behavior());
            self.window.setLevel(NSFloatingWindowLevel);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
        // Changing the style mask drops the first responder; without this, keys go nowhere
        // until the window is clicked (winit does the same in its own `set_style_mask`).
        self.window
            .makeFirstResponder(self.window.contentView().as_deref().map(|v| &**v));
    }

    /// Toggles window visibility between hidden and shown; in window mode, returns to the drop-down.
    pub fn toggle(&self) {
        if self.windowed.get() {
            self.set_windowed(false);
            self.show();
        } else if self.is_visible() {
            self.hide();
        } else {
            self.show();
        }
    }

    /// Returns `true` when the Quake window is marked visible and on-screen.
    pub fn is_visible(&self) -> bool {
        self.visible.get() && self.window.isVisible()
    }

    /// Returns `true` when the Quake window currently holds keyboard focus.
    pub fn is_key_window(&self) -> bool {
        self.window.isKeyWindow()
    }
}

fn ns_view_and_window_from_handle(
    window_handle: &impl HasWindowHandle,
) -> Option<(*mut c_void, Retained<NSWindow>)> {
    let handle = window_handle.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    let raw_view = appkit.ns_view.as_ptr();
    let ns_view_ptr = raw_view.cast::<NSView>();
    if ns_view_ptr.is_null() {
        return None;
    }
    // SAFETY: `raw_window_handle` guarantees `ns_view` points to a live `NSView`
    // on the AppKit main thread.
    let ns_view = unsafe { &*ns_view_ptr };
    let window = ns_view.window()?;
    Some((raw_view, window))
}

fn quake_collection_behavior() -> NSWindowCollectionBehavior {
    NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::IgnoresCycle
        | NSWindowCollectionBehavior::FullScreenAuxiliary
        | NSWindowCollectionBehavior::Stationary
}

fn centered_rect(area: NSRect, size: NSSize) -> NSRect {
    let x = area.origin.x + ((area.size.width - size.width) * 0.5).round();
    let y = area.origin.y + ((area.size.height - size.height) * 0.5).round();
    NSRect::new(NSPoint::new(x, y), size)
}

fn screen_under_cursor(mtm: MainThreadMarker) -> Option<Retained<NSScreen>> {
    let screens = NSScreen::screens(mtm);
    let loc = NSEvent::mouseLocation();
    screens
        .iter()
        .find(|s| {
            let f = s.frame();
            loc.x >= f.origin.x
                && loc.x < f.origin.x + f.size.width
                && loc.y >= f.origin.y
                && loc.y < f.origin.y + f.size.height
        })
        .or_else(|| NSScreen::mainScreen(mtm))
        .or_else(|| screens.iter().next())
}

fn position_on_cursor_screen(window: &NSWindow, mtm: MainThreadMarker, height_ratio: f32) {
    let Some(screen) = screen_under_cursor(mtm) else {
        return;
    };

    let visible = fullscreen_window_frame(&screen, mtm).unwrap_or_else(|| screen.visibleFrame());
    let width = visible.size.width;
    let height = (visible.size.height * f64::from(height_ratio))
        .round()
        .max(MIN_WINDOW_HEIGHT);
    let x = visible.origin.x;
    let y = visible.origin.y + visible.size.height - height;
    let target = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));

    let current = window.frame();
    if frames_match(current, target) {
        return;
    }
    window.setFrame_display(target, true);
}

/// Frame of another app's fullscreen window on `screen`, so the drop-down covers it exactly.
/// `visibleFrame` keeps reserving the menu bar and Dock that a fullscreen Space hides, and AppKit
/// offers no fullscreen-Space query; the on-screen window list does (bounds need no permission).
fn fullscreen_window_frame(screen: &NSScreen, mtm: MainThreadMarker) -> Option<NSRect> {
    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    // SAFETY: `CGWindowListCopyWindowInfo` returns an array of window-info dictionaries keyed by
    // `CFString`s.
    let windows = unsafe { windows.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    // SAFETY: `kCGWindowLayer` / `kCGWindowBounds` are immutable CoreGraphics constants.
    let (layer_key, bounds_key) = unsafe { (kCGWindowLayer, kCGWindowBounds) };
    let (frame, visible) = (screen.frame(), screen.visibleFrame());
    // CG bounds are top-left based on the primary display, the screen whose AppKit origin is 0,0.
    let primary_height = NSScreen::screens(mtm)
        .iter()
        .next()
        .map(|s| s.frame().size.height)?;
    windows.iter().find_map(|info| {
        let layer = info.get(layer_key)?.downcast_ref::<CFNumber>()?.as_i64()?;
        let bounds = info.get(bounds_key)?;
        let mut cg = NSRect::ZERO;
        // SAFETY: `cg` is a valid out-pointer; a non-dictionary value just returns `false`.
        let parsed = unsafe {
            CGRectMakeWithDictionaryRepresentation(bounds.downcast_ref::<CFDictionary>(), &mut cg)
        };
        let window = cg_to_appkit(cg, primary_height);
        (parsed && layer == 0 && is_fullscreen_frame(window, frame, visible)).then_some(window)
    })
}

fn cg_to_appkit(rect: NSRect, primary_height: f64) -> NSRect {
    let y = primary_height - rect.origin.y - rect.size.height;
    NSRect::new(NSPoint::new(rect.origin.x, y), rect.size)
}

/// A fullscreen window spans the screen's width from its bottom edge and reaches past the visible
/// area (into the Dock or menu bar strip); on notched displays it stops below the notch.
fn is_fullscreen_frame(window: NSRect, screen: NSRect, visible: NSRect) -> bool {
    (window.origin.x - screen.origin.x).abs() < FRAME_EPSILON
        && (window.origin.y - screen.origin.y).abs() < FRAME_EPSILON
        && (window.size.width - screen.size.width).abs() < FRAME_EPSILON
        && window.size.height > visible.size.height + FRAME_EPSILON
}

fn frames_match(a: NSRect, b: NSRect) -> bool {
    (a.origin.x - b.origin.x).abs() < FRAME_EPSILON
        && (a.origin.y - b.origin.y).abs() < FRAME_EPSILON
        && (a.size.width - b.size.width).abs() < FRAME_EPSILON
        && (a.size.height - b.size.height).abs() < FRAME_EPSILON
}

/// Returns the current working directory of `pid` using macOS `proc_pidinfo`.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return None;
    };
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let expected = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: `info` points to a zeroed `proc_vnodepathinfo` of size `expected`;
    // `proc_pidinfo` writes at most `expected` bytes and returns bytes written.
    let written = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            expected,
        )
    };
    if written <= 0 || written < expected {
        return None;
    }
    // SAFETY: `proc_pidinfo` succeeded and filled the entire `proc_vnodepathinfo` struct.
    let info = unsafe { info.assume_init() };
    let flat: &[u8] = {
        let ptr = info.pvi_cdir.vip_path.as_ptr().cast::<u8>();
        let len = std::mem::size_of_val(&info.pvi_cdir.vip_path);
        // SAFETY: `vip_path` is a contiguous `[ [c_char; 32]; 32 ]` buffer of `len` bytes.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    };
    let nul_pos = flat.iter().position(|&b| b == 0).unwrap_or(flat.len());
    let path_bytes = flat.get(..nul_pos)?;
    if path_bytes.is_empty() {
        return None;
    }
    let s = std::str::from_utf8(path_bytes).ok()?;
    Some(PathBuf::from(s))
}

/// Returns `true` when the PTY's foreground line discipline is waiting for hidden line input
/// (`ICANON && !ECHO`, e.g. `sudo`, `ssh` password prompt, `passwd`, `read -s`).
pub fn is_password_input_mode(pty_master_fd: i32) -> bool {
    if pty_master_fd < 0 {
        return false;
    }
    // SAFETY: `libc::termios` is a plain C struct where zero-init is valid before `tcgetattr` fills it.
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `pty_master_fd` is an open PTY master fd and `&mut termios` points to valid storage.
    if unsafe { libc::tcgetattr(pty_master_fd, &mut termios) } != 0 {
        return false;
    }
    is_password_lflag(termios.c_lflag)
}

fn is_password_lflag(lflag: libc::tcflag_t) -> bool {
    (lflag & libc::ICANON) != 0 && (lflag & libc::ECHO) == 0
}

/// Returns the basename of the non-shell foreground process running on this PTY, if any.
/// Falls back to `"running process"` when a foreground process group exists but `argv` cannot
/// be read (for example `sudo` / root-owned processes).
pub fn foreground_process_name(pty_master_fd: i32, shell_pid: u32) -> Option<String> {
    if pty_master_fd < 0 {
        return None;
    }
    // SAFETY: `pty_master_fd` is an open PTY master file descriptor owned by the live tab.
    let fg_pgrp = unsafe { libc::tcgetpgrp(pty_master_fd) };
    if fg_pgrp <= 0 || u32::try_from(fg_pgrp).ok() == Some(shell_pid) {
        return None;
    }

    let name = process_argv(fg_pgrp)
        .and_then(|argv| {
            let bin = argv.first()?;
            let base = Path::new(bin).file_name()?.to_str()?;
            let clean: String = base.chars().filter(|c| !c.is_control()).collect();
            (!clean.is_empty()).then_some(clean)
        })
        .unwrap_or_else(|| "running process".to_owned());
    Some(name)
}

/// Inspects the PTY foreground process group and returns its `argv` if it is `ssh` without control chars.
pub fn foreground_ssh_command(pty_master_fd: i32, shell_pid: u32) -> Option<Vec<String>> {
    if pty_master_fd < 0 {
        return None;
    }
    // SAFETY: `pty_master_fd` is an open PTY master file descriptor owned by the live tab.
    let fg_pgrp = unsafe { libc::tcgetpgrp(pty_master_fd) };
    if fg_pgrp <= 0 || u32::try_from(fg_pgrp).ok() == Some(shell_pid) {
        return None;
    }

    let argv = process_argv(fg_pgrp)?;
    let bin = argv.first()?;
    let name = Path::new(bin).file_name()?.to_str()?;
    if name == "ssh"
        && !argv
            .iter()
            .any(|arg| crate::session::has_control_chars(arg))
    {
        Some(argv)
    } else {
        None
    }
}

fn process_argv(pid: libc::pid_t) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: Standard macOS two-step `sysctl` size query with null output pointer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 8
    {
        return None;
    }

    let alloc_len = size.clamp(8, 65_536);
    let mut buf = vec![0u8; alloc_len];
    let mut actual = alloc_len;
    // SAFETY: `buf` has capacity `alloc_len` and receives at most `actual` bytes from `sysctl`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut actual,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buf.truncate(actual);

    let argc_bytes = buf.get(..4)?;
    let argc = i32::from_ne_bytes([
        *argc_bytes.first()?,
        *argc_bytes.get(1)?,
        *argc_bytes.get(2)?,
        *argc_bytes.get(3)?,
    ]);
    if argc <= 0 || argc > 256 {
        return None;
    }

    // Skip executable path (`exec_path\0`) and NUL padding bytes.
    let mut pos = 4usize;
    while let Some(&b) = buf.get(pos) {
        pos = pos.saturating_add(1);
        if b == 0 {
            break;
        }
    }
    while buf.get(pos) == Some(&0) {
        pos = pos.saturating_add(1);
    }

    let mut argv = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        let tail = buf.get(pos..)?;
        let cstr = CStr::from_bytes_until_nul(tail).ok()?;
        let s = cstr.to_str().ok()?.to_owned();
        pos = pos.saturating_add(cstr.to_bytes_with_nul().len());
        argv.push(s);
    }
    Some(argv)
}

fn quick_action_workflow_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| {
        PathBuf::from(h)
            .join("Library")
            .join("Services")
            .join("Toggle bliq.workflow")
    })
}

/// Returns `true` if the `Toggle bliq` macOS Quick Action workflow is installed.
pub fn quick_action_installed() -> bool {
    quick_action_workflow_dir().is_some_and(|p| p.exists())
}

/// Reads the live keyboard shortcut assigned to `Toggle bliq` in macOS Services (`pbs`), if any.
pub fn quick_action_shortcut() -> Option<String> {
    let output = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "pbs", "NSServicesStatus"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_quick_action_shortcut(&text)
}

/// Parses `defaults read pbs NSServicesStatus` output for the `Toggle bliq` shortcut.
pub fn parse_quick_action_shortcut(pbs_output: &str) -> Option<String> {
    let marker = pbs_output.find("Toggle bliq")?;
    let after_marker = pbs_output.get(marker..)?;
    let brace_open = after_marker.find('{')?;
    let body_start = after_marker.get(brace_open + 1..)?;
    let brace_close = body_start.find('}')?;
    let block = body_start.get(..brace_close)?;

    let key_idx = block.find("key_equivalent")?;
    let after_key = block.get(key_idx..)?;
    let eq_idx = after_key.find('=')?;
    let after_eq = after_key.get(eq_idx + 1..)?.trim_start();
    let quoted = after_eq.strip_prefix('"')?;
    let end_quote = quoted.find('"')?;
    let raw = quoted.get(..end_quote)?;
    decode_ns_key_equivalent(raw)
}

fn decode_ns_key_equivalent(raw: &str) -> Option<String> {
    let mut rest = raw;
    if rest.is_empty() {
        return None;
    }

    let mut parts: Vec<&'static str> = Vec::with_capacity(5);
    loop {
        if let Some(next) = rest.strip_prefix('^') {
            parts.push("Ctrl");
            rest = next;
        } else if let Some(next) = rest.strip_prefix('~') {
            parts.push("Option");
            rest = next;
        } else if let Some(next) = rest.strip_prefix('$') {
            parts.push("Shift");
            rest = next;
        } else if let Some(next) = rest.strip_prefix('@') {
            parts.push("Cmd");
            rest = next;
        } else {
            break;
        }
    }

    if rest.is_empty() {
        return None;
    }

    let key_owned: String = if let Some(hex) = rest
        .strip_prefix("\\U")
        .or_else(|| rest.strip_prefix("\\u"))
        && let Ok(code) = u32::from_str_radix(hex, 16)
        && (0xF704..=0xF70F).contains(&code)
    {
        format!("F{}", code - 0xF704 + 1)
    } else if let Some(ch) = rest.chars().next()
        && rest.chars().count() == 1
    {
        let code = ch as u32;
        if (0xF704..=0xF70F).contains(&code) {
            format!("F{}", code - 0xF704 + 1)
        } else if ch == ' ' {
            "Space".to_owned()
        } else if ch.is_ascii_graphic() {
            ch.to_ascii_uppercase().to_string()
        } else {
            rest.to_owned()
        }
    } else {
        rest.to_owned()
    };

    let mut out = String::new();
    for part in parts {
        out.push_str(part);
        out.push('+');
    }
    out.push_str(&key_owned);
    Some(out)
}

/// Generates `Info.plist` and `document.wflow` XML contents for a macOS Quick Action running `bliq toggle`.
pub fn build_quick_action_files(exe_path: &Path) -> (String, String) {
    let cmd = format!("{} toggle", posix_shell_quote(&exe_path.to_string_lossy()));
    let escaped_cmd = xml_escape(&cmd);

    let info_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NSServices</key>
	<array>
		<dict>
			<key>NSMenuItem</key>
			<dict>
				<key>default</key>
				<string>Toggle bliq</string>
			</dict>
			<key>NSMessage</key>
			<string>runWorkflowAsService</string>
		</dict>
	</array>
</dict>
</plist>
"#
    .to_owned();

    let document_wflow = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AMApplicationBuild</key>
	<string>523</string>
	<key>AMApplicationVersion</key>
	<string>2.10</string>
	<key>AMDocumentVersion</key>
	<string>2</string>
	<key>actions</key>
	<array>
		<dict>
			<key>action</key>
			<dict>
				<key>AMAccepts</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Optional</key>
					<true/>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>AMActionVersion</key>
				<string>2.0.3</string>
				<key>AMApplication</key>
				<array>
					<string>Automator</string>
				</array>
				<key>AMParameterProperties</key>
				<dict>
					<key>COMMAND_STRING</key>
					<dict/>
					<key>CheckedForUserDefaultShell</key>
					<dict/>
					<key>inputMethod</key>
					<dict/>
					<key>shell</key>
					<dict/>
					<key>source</key>
					<dict/>
				</dict>
				<key>AMProvides</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>ActionBundlePath</key>
				<string>/System/Library/Automator/Run Shell Script.action</string>
				<key>ActionName</key>
				<string>Run Shell Script</string>
				<key>ActionParameters</key>
				<dict>
					<key>COMMAND_STRING</key>
					<string>{escaped_cmd}</string>
					<key>CheckedForUserDefaultShell</key>
					<true/>
					<key>inputMethod</key>
					<integer>1</integer>
					<key>shell</key>
					<string>/bin/zsh</string>
					<key>source</key>
					<string></string>
				</dict>
				<key>BundleIdentifier</key>
				<string>com.apple.RunShellScript</string>
				<key>CFBundleVersion</key>
				<string>2.0.3</string>
				<key>CanShowSelectedItemsWhenRun</key>
				<false/>
				<key>CanShowWhenRun</key>
				<false/>
				<key>Category</key>
				<array>
					<string>AMCategoryUtilities</string>
				</array>
				<key>Class Name</key>
				<string>RunShellScriptAction</string>
				<key>InputUUID</key>
				<string>8D8D8B2A-2C3E-4A9E-9A5E-1D2E3F4A5B6C</string>
				<key>Keywords</key>
				<array>
					<string>Shell</string>
					<string>Script</string>
				</array>
				<key>OutputUUID</key>
				<string>1A2B3C4D-5E6F-4789-ABCD-0123456789EF</string>
				<key>UUID</key>
				<string>A1B2C3D4-E5F6-4789-8123-456789ABCDEF</string>
				<key>UnlocalizedApplications</key>
				<array>
					<string>Automator</string>
				</array>
			</dict>
		</dict>
	</array>
	<key>connectors</key>
	<dict/>
	<key>workflowMetaData</key>
	<dict>
		<key>workflowTypeIdentifier</key>
		<string>com.apple.ServicesMenu.services-workflow</string>
	</dict>
</dict>
</plist>
"#
    );

    (info_plist, document_wflow)
}

/// Installs `~/Library/Services/Toggle bliq.workflow` and refreshes the macOS Services cache.
pub fn install_quick_action(exe_path: &Path) -> std::io::Result<PathBuf> {
    let Some(workflow_dir) = quick_action_workflow_dir() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME environment variable is not set",
        ));
    };
    let contents_dir = workflow_dir.join("Contents");
    std::fs::create_dir_all(&contents_dir)?;
    let (info_plist, document_wflow) = build_quick_action_files(exe_path);
    std::fs::write(contents_dir.join("Info.plist"), info_plist)?;
    std::fs::write(contents_dir.join("document.wflow"), document_wflow)?;
    std::thread::spawn(|| {
        let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
            .arg("-update")
            .status();
    });
    Ok(workflow_dir)
}

/// Repoints the `/Applications/bliq` Finder alias at the running bundle after a `brew upgrade`.
/// Finder resolves the `opt` symlink into `Cellar/bliq/<version>/bliq.app` when it makes the
/// alias, so each upgrade leaves it on a removed version (blank icon, nothing to launch). Never
/// creates an alias and leaves one alone unless it names another version of this same install.
pub fn repair_applications_alias() {
    let Some(bundle) = running_bundle() else {
        return;
    };
    objc2::rc::autoreleasepool(
        |_| match repair_alias(Path::new(APPLICATIONS_ALIAS), &bundle) {
            Ok(true) => log::info!("Repointed {APPLICATIONS_ALIAS} at {}", bundle.display()),
            Ok(false) => {}
            Err(err) => log::warn!("Failed to repoint {APPLICATIONS_ALIAS}: {err}"),
        },
    );
}

/// `.../bliq.app` for an executable at `.../bliq.app/Contents/MacOS/bliq`, symlinks resolved like
/// the paths Finder stores in aliases.
fn running_bundle() -> Option<PathBuf> {
    let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

/// Rewrites the alias when it targets a sibling version directory of `bundle`; `Ok(true)` if it did.
fn repair_alias(alias: &Path, bundle: &Path) -> Result<bool, String> {
    let Some(target) = alias_target(alias) else {
        return Ok(false);
    };
    let same_install = target.parent().and_then(Path::parent).is_some()
        && target.parent().and_then(Path::parent) == bundle.parent().and_then(Path::parent);
    if target == bundle || target.file_name() != bundle.file_name() || !same_install {
        return Ok(false);
    }
    write_alias(alias, bundle)?;
    Ok(true)
}

/// Path stored in a Finder alias file, read without resolving it (the target may be gone). `None`
/// if the file is missing or not an alias.
fn alias_target(alias: &Path) -> Option<PathBuf> {
    let url = file_url(alias)?;
    let data = NSURL::bookmarkDataWithContentsOfURL_error(&url).ok()?;
    // SAFETY: `NSURLPathKey` is an immutable Foundation constant initialized before `main`.
    let path_key = unsafe { NSURLPathKey };
    let values =
        NSURL::resourceValuesForKeys_fromBookmarkData(&NSArray::from_slice(&[path_key]), &data)?;
    let path = values.objectForKey(path_key)?.downcast::<NSString>().ok()?;
    Some(PathBuf::from(path.to_string()))
}

fn write_alias(alias: &Path, target: &Path) -> Result<(), String> {
    let (Some(alias_url), Some(target_url)) = (file_url(alias), file_url(target)) else {
        return Err("path is not valid UTF-8".to_owned());
    };
    let data = target_url
        .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
            NSURLBookmarkCreationOptions::SuitableForBookmarkFile,
            None,
            None,
        )
        .map_err(|err| err.localizedDescription().to_string())?;
    NSURL::writeBookmarkData_toURL_options_error(&data, &alias_url, 0)
        .map_err(|err| err.localizedDescription().to_string())
}

fn file_url(path: &Path) -> Option<Retained<NSURL>> {
    Some(NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?)))
}

/// Opens an `http://`, `https://`, or `mailto:` URL in the user's default handler.
pub fn open_url(uri: &str) -> bool {
    let Some(url) = NSURL::URLWithString(&NSString::from_str(uri)) else {
        return false;
    };
    NSWorkspace::sharedWorkspace().openURL(&url)
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFBooleanGetValue(boolean: *const c_void) -> bool;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFRelease(cf: *const c_void);
}

unsafe fn cf_dict_bool(dict: *const c_void, key: &str) -> Option<bool> {
    let ns_key = NSString::from_str(key);
    let key_ptr = std::ptr::from_ref(&*ns_key).cast::<c_void>();
    // SAFETY: Caller guarantees `dict` is a valid non-null `CFDictionaryRef`, and `key_ptr`
    // points to a live toll-free bridged `NSString` (`CFStringRef`).
    let val = unsafe { CFDictionaryGetValue(dict, key_ptr) };
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` is a non-null `CFTypeRef` borrowed from `dict`; we check `CFGetTypeID`
    // matches `CFBooleanGetTypeID()` before calling `CFBooleanGetValue`.
    unsafe {
        if CFGetTypeID(val) == CFBooleanGetTypeID() {
            Some(CFBooleanGetValue(val))
        } else {
            None
        }
    }
}

/// Returns `true` when the macOS session is locked or not active on the console.
pub fn is_screen_locked() -> bool {
    // SAFETY: `CGSessionCopyCurrentDictionary` takes no parameters and returns either null or
    // a newly retained `CFDictionaryRef` that we release with `CFRelease` below.
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return true;
    }
    // SAFETY: `dict` is a valid non-null `CFDictionaryRef` owned by this function.
    let locked = unsafe { cf_dict_bool(dict, "CGSSessionScreenIsLocked") };
    // SAFETY: `dict` is a valid non-null `CFDictionaryRef` owned by this function.
    let on_console = unsafe { cf_dict_bool(dict, "kCGSSessionOnConsoleKey") };
    // SAFETY: `dict` was returned by `CGSessionCopyCurrentDictionary` (Create/Copy rule).
    unsafe { CFRelease(dict) };

    locked == Some(true) || on_console == Some(false)
}

/// Delivers a macOS Notification Center notification unless the session is locked.
/// Respects Focus / Do Not Disturb natively (never bypasses via `NSBeep()`).
pub fn send_notification(title: &str, subtitle: Option<&str>, body: &str) {
    if is_screen_locked() {
        return;
    }
    let body = body.to_owned();
    let title = title.to_owned();
    let subtitle = subtitle.unwrap_or("").to_owned();
    std::thread::spawn(move || {
        const SCRIPT: &str = r#"on run argv
  if (count of argv) >= 3 and (item 3 of argv) is not "" then
    display notification (item 1 of argv) with title (item 2 of argv) subtitle (item 3 of argv) sound name "default"
  else
    display notification (item 1 of argv) with title (item 2 of argv) sound name "default"
  end if
end run"#;
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", SCRIPT, &body, &title, &subtitle])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

/// Opens macOS System Settings directly on Keyboard Shortcuts.
pub fn open_keyboard_shortcuts_settings() {
    let _ = std::process::Command::new("/usr/bin/open")
        .arg("x-apple.systempreferences:com.apple.Keyboard-Settings.extension")
        .spawn();
}

/// Detects whether macOS has any keyboard configured with `Ctrl <-> Cmd` modifier swapping.
pub fn has_ctrl_cmd_modifier_swap() -> bool {
    let Ok(output) = std::process::Command::new("/usr/bin/defaults")
        .args(["-currentHost", "read", "-g"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_ctrl_cmd_modifier_swap(&text)
}

/// Parses `defaults -currentHost read -g` output for a `Ctrl -> Cmd` HID modifier mapping.
pub fn parse_ctrl_cmd_modifier_swap(defaults_output: &str) -> bool {
    const MODIFIER_MAPPING_PREFIX: &str = "com.apple.keyboard.modifiermapping.";
    const HID_LEFT_CTRL: u64 = 0x7_0000_00E0;
    const HID_RIGHT_CTRL: u64 = 0x7_0000_00E4;
    const HID_LEFT_CMD: u64 = 0x7_0000_00E3;
    const HID_RIGHT_CMD: u64 = 0x7_0000_00E7;

    let is_hid_ctrl = |code: u64| matches!(code, HID_LEFT_CTRL | HID_RIGHT_CTRL);
    let is_hid_cmd = |code: u64| matches!(code, HID_LEFT_CMD | HID_RIGHT_CMD);

    let mut search_from = 0usize;
    while let Some(rel_idx) = defaults_output
        .get(search_from..)
        .and_then(|rest| rest.find(MODIFIER_MAPPING_PREFIX))
    {
        let start = search_from + rel_idx + MODIFIER_MAPPING_PREFIX.len();
        let Some(after_key) = defaults_output.get(start..) else {
            break;
        };
        let Some(paren_open) = after_key.find('(') else {
            search_from = start;
            continue;
        };
        let Some(after_open) = after_key.get(paren_open + 1..) else {
            break;
        };
        let Some(paren_close) = after_open.find(");") else {
            search_from = start + paren_open + 1;
            continue;
        };
        let Some(array_body) = after_open.get(..paren_close) else {
            break;
        };

        let mut dict_from = 0usize;
        while let Some(dict_rel_open) = array_body.get(dict_from..).and_then(|s| s.find('{')) {
            let dict_start = dict_from + dict_rel_open + 1;
            let Some(after_dict_open) = array_body.get(dict_start..) else {
                break;
            };
            let Some(dict_close) = after_dict_open.find('}') else {
                break;
            };
            if let Some(dict_body) = after_dict_open.get(..dict_close)
                && let (Some(src), Some(dst)) = (
                    parse_hid_mapping_value(dict_body, "HIDKeyboardModifierMappingSrc"),
                    parse_hid_mapping_value(dict_body, "HIDKeyboardModifierMappingDst"),
                )
                && is_hid_ctrl(src)
                && is_hid_cmd(dst)
            {
                return true;
            }
            dict_from = dict_start + dict_close + 1;
        }

        search_from = start + paren_open + 1 + paren_close + 2;
    }

    false
}

fn parse_hid_mapping_value(dict_body: &str, field: &str) -> Option<u64> {
    let idx = dict_body.find(field)?;
    let after_field = dict_body.get(idx + field.len()..)?;
    let eq_idx = after_field.find('=')?;
    let after_eq = after_field.get(eq_idx + 1..)?.trim_start();
    let digits: String = after_eq
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

fn posix_shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_password_input_mode_only_for_canonical_no_echo() {
        assert!(is_password_lflag(libc::ICANON));
        assert!(!is_password_lflag(libc::ICANON | libc::ECHO));
        assert!(!is_password_lflag(0));
        assert!(!is_password_lflag(libc::ECHO));
    }

    #[test]
    fn detects_fullscreen_windows_but_not_zoomed_ones() {
        let rect = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        let screen = rect(0.0, 0.0, 3440.0, 1440.0);
        // Dock at the bottom (89 pt) and menu bar at the top (30 pt).
        let visible = rect(0.0, 89.0, 3440.0, 1321.0);

        assert!(is_fullscreen_frame(screen, screen, visible));
        // Notched display: the fullscreen app stops below the notch.
        assert!(is_fullscreen_frame(
            rect(0.0, 0.0, 3440.0, 1408.0),
            screen,
            visible
        ));
        // A zoomed window fills only the visible area.
        assert!(!is_fullscreen_frame(visible, screen, visible));
        assert!(!is_fullscreen_frame(
            rect(0.0, 0.0, 1720.0, 1440.0),
            screen,
            visible
        ));

        // CG top-left coordinates: a window at the top of a 1440 pt primary display.
        assert_eq!(
            cg_to_appkit(rect(0.0, 0.0, 3440.0, 30.0), 1440.0),
            rect(0.0, 1410.0, 3440.0, 30.0)
        );
    }

    #[test]
    fn menu_symbols_resolve_to_system_images() {
        for &(label, symbol) in MENU_SYMBOLS {
            let image = render_menu_symbol(symbol)
                .unwrap_or_else(|| panic!("missing SF Symbol '{symbol}' for '{label}'"));
            assert!(
                image.isTemplate(),
                "baked icon for '{label}' must stay a template image"
            );
            assert_eq!(
                image.size(),
                NSSize::new(MENU_ICON_WIDTH, MENU_ICON_HEIGHT),
                "unexpected menu icon canvas size for '{label}'"
            );
        }
    }

    #[test]
    fn applications_alias_follows_only_a_new_version_of_the_same_install() {
        let tmp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = tmp.join(format!("bliq-alias-test-{}", std::process::id()));
        let old = root.join("Cellar/bliq/0.1.0/bliq.app");
        let new = root.join("Cellar/bliq/0.1.1/bliq.app");
        let dev = root.join("target/release/bliq.app");
        for dir in [&old, &new, &dev] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let alias = root.join("bliq");

        write_alias(&alias, &old).unwrap();
        // What `brew upgrade` + cleanup leaves behind: the alias names a removed version.
        std::fs::remove_dir_all(&old).unwrap();
        assert_eq!(alias_target(&alias), Some(old.clone()));

        assert_eq!(
            repair_alias(&alias, &dev),
            Ok(false),
            "a dev build must not take the alias"
        );
        assert_eq!(repair_alias(&alias, &new), Ok(true));
        assert_eq!(alias_target(&alias), Some(new.clone()));
        assert_eq!(repair_alias(&alias, &new), Ok(false), "already current");
        assert_eq!(repair_alias(&root.join("missing"), &new), Ok(false));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn quick_action_xml_escapes_path_properly() {
        let path = Path::new("/Users/a & b/target/release/bliq");
        let (info, wflow) = build_quick_action_files(path);
        assert!(info.contains("Toggle bliq"));
        assert!(wflow.contains("'/Users/a &amp; b/target/release/bliq' toggle"));
        assert!(wflow.contains("com.apple.ServicesMenu.services-workflow"));
    }

    #[test]
    fn parse_quick_action_shortcut_detects_f12_and_modifiers() {
        let f12_sample = r#"{
    "(null) - Toggle bliq - runWorkflowAsService" =     {
        "key_equivalent" = "\Uf70f";
    };
}"#;
        assert_eq!(
            parse_quick_action_shortcut(f12_sample).as_deref(),
            Some("F12")
        );

        let mod_sample = r#"
    "Toggle bliq" = {
        "key_equivalent" = "@~k";
    };
"#;
        assert_eq!(
            parse_quick_action_shortcut(mod_sample).as_deref(),
            Some("Cmd+Option+K")
        );

        let empty_sample = r#"
    "Toggle bliq" = {
        "key_equivalent" = "";
    };
"#;
        assert_eq!(parse_quick_action_shortcut(empty_sample), None);
        assert_eq!(parse_quick_action_shortcut("unrelated"), None);
    }

    #[test]
    fn parse_ctrl_cmd_modifier_swap_detects_swapped_mappings_only() {
        let swapped_dst_first = r#"{
    "com.apple.keyboard.modifiermapping.1133-50504-0" = (
        {
            HIDKeyboardModifierMappingDst = 30064771303;
            HIDKeyboardModifierMappingSrc = 30064771300;
        },
        {
            HIDKeyboardModifierMappingDst = 30064771296;
            HIDKeyboardModifierMappingSrc = 30064771299;
        }
    );
}"#;
        assert!(parse_ctrl_cmd_modifier_swap(swapped_dst_first));

        let swapped_src_first = r#"{
    "com.apple.keyboard.modifiermapping.13364-3617-0" = (
        {
            HIDKeyboardModifierMappingSrc = 30064771296;
            HIDKeyboardModifierMappingDst = 30064771299;
        }
    );
}"#;
        assert!(parse_ctrl_cmd_modifier_swap(swapped_src_first));

        let identity_only = r#"{
    "com.apple.keyboard.modifiermapping.7247-132-0" = (
        {
            HIDKeyboardModifierMappingDst = 30064771296;
            HIDKeyboardModifierMappingSrc = 30064771296;
        },
        {
            HIDKeyboardModifierMappingDst = 30064771299;
            HIDKeyboardModifierMappingSrc = 30064771299;
        }
    );
}"#;
        assert!(!parse_ctrl_cmd_modifier_swap(identity_only));

        let capslock_to_ctrl = r#"{
    "com.apple.keyboard.modifiermapping.7247-132-0" = (
        {
            HIDKeyboardModifierMappingSrc = 30064771129;
            HIDKeyboardModifierMappingDst = 30064771296;
        }
    );
}"#;
        assert!(!parse_ctrl_cmd_modifier_swap(capslock_to_ctrl));
        assert!(!parse_ctrl_cmd_modifier_swap(""));
        assert!(!parse_ctrl_cmd_modifier_swap(
            r#"{ "AppleLanguages" = ( "en-US" ); }"#
        ));
    }

    #[test]
    fn screen_lock_check_resolves_session_dictionary() {
        let _locked = is_screen_locked();
    }
}
