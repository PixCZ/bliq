//! Pure `winit 0.30` + `wgpu 30` (Metal) event loop, input handler, and GPU UI renderer.

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::index::Side;
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};
use unicode_width::UnicodeWidthChar;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

use crate::config::{self, ColorPalette, Config, KeymapProfile};
use crate::glyphs::{CellMetrics, GlyphKey};
use crate::gpu::{GpuState, QuadInstance};
use crate::ipc::{self, IpcCommand, IpcListenerGuard};
use crate::keymap::{
    self, Key, KeyAction, KeymapOptions, Modifiers, MouseButton, MouseEventKind, TermKeyMode,
};
#[cfg(target_os = "macos")]
use crate::macos;
use crate::scrollback::{CellStyle, RgbColor, StoredColor};
use crate::session::{PaneScrollback, SavedSession};
use crate::settings_ui::{SettingsAction, SettingsWindow, SettingsWindowEvent};
use crate::terminal::{PaneSide, SpawnGrid, TabManager, TerminalSnapshot, WakeupCallback};

const FOCUS_GRACE_PERIOD: Duration = Duration::from_millis(250);
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(350);
const NO_HOTKEY_ID: u64 = u64::MAX;

const TRAY_TOGGLE_ID: &str = "tray_toggle";
const TRAY_NEW_TAB_ID: &str = "tray_new_tab";
const TRAY_SETTINGS_ID: &str = "tray_settings";
const TRAY_QUIT_ID: &str = "tray_quit";

const BTN_ACTIVE_BG: [f32; 4] = [76.0 / 255.0, 86.0 / 255.0, 106.0 / 255.0, 1.0];
const TEXT_MUTED: [f32; 4] = [165.0 / 255.0, 173.0 / 255.0, 186.0 / 255.0, 1.0];

#[derive(Debug, Clone)]
pub enum UserEvent {
    Wakeup,
    Ipc(IpcCommand),
    HotkeyToggle,
    TrayToggle,
    TrayNewTab,
    TraySettings,
    TrayQuit,
    /// SIGTERM/SIGINT/SIGHUP (launchd stopping the agent, logout, shutdown).
    Terminate,
    ContextAction(ContextAction),
    FontSelected {
        family: String,
        size: f32,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum ContextAction {
    Copy,
    Paste,
    PasteSelection,
    ClearScrollback,
    NewTab,
    SplitRight,
    CloseTab,
    FontIncrease,
    FontDecrease,
    FontReset,
    ToggleWindowMode,
    OpenSettings,
    Quit,
}

/// Right-click menu plus the items whose state follows the active tab.
struct ContextMenu {
    menu: Menu,
    split: MenuItem,
    close: MenuItem,
    window_mode: MenuItem,
}

#[derive(Debug, Clone, Copy)]
enum UiAction {
    SelectTab(usize),
    CloseTab(usize),
    NewTab,
    ToggleSettings,
    HideWindow,
    ScrollToBottom(PaneSide),
}

#[derive(Debug, Clone, Copy)]
struct PaneRect {
    side: PaneSide,
    outer_x: f32,
    outer_w: f32,
    x: f32,
    y: f32,
    cols: u16,
    rows: u16,
}

#[derive(Debug, Clone, Copy)]
struct ViewportLayout {
    left: PaneRect,
    right: Option<PaneRect>,
    divider_x: Option<f32>,
    divider_w: f32,
    term_h: f32,
    tab_bar_h: f32,
    cw: u16,
    ch: u16,
}

impl ViewportLayout {
    fn pane_rect_for(&self, side: PaneSide) -> PaneRect {
        match side {
            PaneSide::Left => self.left,
            PaneSide::Right => self.right.unwrap_or(self.left),
        }
    }

    fn hit_pane(&self, px: f32) -> PaneRect {
        match self.right {
            Some(right) if px >= right.outer_x => right,
            _ => self.left,
        }
    }
}

struct PaneRenderTheme {
    palette: &'static ColorPalette,
    fg_default: [f32; 4],
    selection_bg: [f32; 4],
    cursor_color: [f32; 4],
    cursor_block_color: [f32; 4],
    scale: f32,
    cell_w: f32,
    cell_h: f32,
    term_h: f32,
}

struct HitRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    action: UiAction,
}

impl HitRect {
    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

pub struct QuakeApp {
    proxy: EventLoopProxy<UserEvent>,
    wakeup: WakeupCallback,
    wakeup_pending: Arc<AtomicBool>,
    session_save_seq: Arc<AtomicU64>,
    session_save_lock: Arc<Mutex<()>>,
    config: Config,
    start_hidden: bool,
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    tabs: TabManager,
    instances: Vec<QuadInstance>,
    hit_rects: Vec<HitRect>,
    _ipc_guard: Option<IpcListenerGuard>,
    hotkey_manager: Option<GlobalHotKeyManager>,
    registered_hotkey: Option<HotKey>,
    active_hotkey_id: Arc<AtomicU64>,
    tray_icon: Option<TrayIcon>,
    context_menu: Option<ContextMenu>,
    modifiers: ModifiersState,
    cursor_px: [f32; 2],
    last_grid: (u16, u16, u16, u16),
    dragging_selection: bool,
    selection_pane: Option<PaneSide>,
    selection_anchor: Option<(usize, usize, Side)>,
    selection_dragged: bool,
    last_click_at: Option<Instant>,
    last_click_cell: Option<(usize, usize)>,
    click_streak: u8,
    primary_selection: Option<(String, isize)>,
    mouse_pressed_button: Option<MouseButton>,
    mouse_pressed_pane: Option<PaneSide>,
    last_mouse_cell: Option<(usize, usize)>,
    scroll_accum: f32,
    settings_window: Option<SettingsWindow>,
    recording_hotkey: bool,
    detected_ctrl_cmd_swap: bool,
    available_shells: Vec<String>,
    in_context_menu: bool,
    first_frame_done: bool,
    atlas_retry_done: bool,
    surface_retry_done: bool,
}

impl QuakeApp {
    pub fn new(proxy: EventLoopProxy<UserEvent>, config: Config, start_hidden: bool) -> Self {
        let wakeup_proxy = proxy.clone();
        let wakeup_pending = Arc::new(AtomicBool::new(false));
        let wakeup_flag = Arc::clone(&wakeup_pending);
        let wakeup: WakeupCallback = Arc::new(move || {
            if !wakeup_flag.swap(true, Ordering::AcqRel) {
                let _ = wakeup_proxy.send_event(UserEvent::Wakeup);
            }
        });

        let available_shells = config::available_shells();
        let tabs = TabManager::new(config.color_scheme);

        Self {
            proxy,
            wakeup,
            wakeup_pending,
            session_save_seq: Arc::new(AtomicU64::new(0)),
            session_save_lock: Arc::new(Mutex::new(())),
            config,
            start_hidden,
            window: None,
            gpu: None,
            tabs,
            instances: Vec::with_capacity(4096),
            hit_rects: Vec::with_capacity(32),
            _ipc_guard: None,
            hotkey_manager: None,
            registered_hotkey: None,
            active_hotkey_id: Arc::new(AtomicU64::new(NO_HOTKEY_ID)),
            tray_icon: None,
            context_menu: None,
            modifiers: ModifiersState::empty(),
            cursor_px: [0.0, 0.0],
            last_grid: (120, 30, 8, 16),
            dragging_selection: false,
            selection_pane: None,
            selection_anchor: None,
            selection_dragged: false,
            last_click_at: None,
            last_click_cell: None,
            click_streak: 0,
            primary_selection: None,
            mouse_pressed_button: None,
            mouse_pressed_pane: None,
            last_mouse_cell: None,
            scroll_accum: 0.0,
            settings_window: None,
            recording_hotkey: false,
            detected_ctrl_cmd_swap: false,
            available_shells,
            in_context_menu: false,
            first_frame_done: false,
            atlas_retry_done: false,
            surface_retry_done: false,
        }
    }

    fn init_window_and_services(&mut self, event_loop: &ActiveEventLoop) {
        let attrs = Window::default_attributes()
            .with_title("bliq")
            .with_decorations(false)
            // The drop-down's size comes from height_ratio; window mode sets its own Resizable mask.
            .with_resizable(false)
            .with_transparent(true)
            .with_inner_size(LogicalSize::new(1200.0, 720.0));

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                log::error!("Failed to create window: {err}");
                event_loop.exit();
                return;
            }
        };

        #[cfg(target_os = "macos")]
        let _ = macos::init_from_window(&*window, self.config.height_ratio);

        let gpu = match GpuState::new(
            Arc::clone(&window),
            &self.config.font_family,
            self.config.font_size,
        ) {
            Ok(g) => g,
            Err(err) => {
                log::error!("Failed to initialize wgpu Metal surface: {err}");
                event_loop.exit();
                return;
            }
        };

        let metrics = gpu.metrics();
        let (surf_w, surf_h) = gpu.surface_size_px();
        let scale = gpu.scale_factor();
        let full_layout = compute_viewport_layout(surf_w, surf_h, scale, &metrics, false);
        let split_layout = compute_viewport_layout(surf_w, surf_h, scale, &metrics, true);
        let (cols, rows, cw, ch) = (
            full_layout.left.cols,
            full_layout.left.rows,
            full_layout.cw,
            full_layout.ch,
        );
        self.last_grid = (cols, rows, cw, ch);

        self.tabs.set_window_visible(!self.start_hidden);
        if self.config.restore_session
            && let Some(saved) = SavedSession::load()
        {
            self.tabs.restore_session(
                saved,
                SpawnGrid {
                    full_cols: cols,
                    split_cols: split_layout.left.cols,
                    rows,
                    cell_w: cw,
                    cell_h: ch,
                },
                &self.config,
                Arc::clone(&self.wakeup),
            );
        }
        if self.tabs.is_empty()
            && let Err(err) =
                self.tabs
                    .new_tab(cols, rows, cw, ch, &self.config, Arc::clone(&self.wakeup))
        {
            log::error!("Failed to spawn initial terminal tab: {err}");
        }

        // IPC socket listener -> dispatches show/hide/toggle immediately onto macOS main queue.
        let ipc_proxy = self.proxy.clone();
        self._ipc_guard = ipc::spawn_listener(ipc::default_socket_path(), move |cmd| {
            let proxy = ipc_proxy.clone();
            #[cfg(target_os = "macos")]
            macos::dispatch_main(move || {
                match cmd {
                    IpcCommand::Toggle => {
                        macos::toggle_from(macos::ToggleSource::Ipc);
                    }
                    IpcCommand::Show | IpcCommand::NewTab => {
                        macos::show();
                    }
                    IpcCommand::Hide => {
                        macos::hide();
                    }
                    IpcCommand::Quit => {}
                }
                let _ = proxy.send_event(UserEvent::Ipc(cmd));
            });
            #[cfg(not(target_os = "macos"))]
            {
                let _ = proxy.send_event(UserEvent::Ipc(cmd));
            }
        })
        .map_err(|err| log::warn!("Failed to start IPC socket listener: {err}"))
        .ok();

        // Global hotkey manager (live re-registerable without restart).
        self.hotkey_manager = GlobalHotKeyManager::new()
            .map_err(|err| log::warn!("Failed to initialize global hotkey manager: {err}"))
            .ok();
        self.registered_hotkey = register_hotkey_from_config(
            self.hotkey_manager.as_ref(),
            self.config.hotkey.as_deref(),
            &self.active_hotkey_id,
        );
        let hk_proxy = self.proxy.clone();
        let hk_id_ref = Arc::clone(&self.active_hotkey_id);
        GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
            let expected = hk_id_ref.load(Ordering::Acquire);
            if ev.state == HotKeyState::Pressed && u64::from(ev.id) == expected {
                let proxy = hk_proxy.clone();
                #[cfg(target_os = "macos")]
                macos::dispatch_main(move || {
                    macos::toggle_from(macos::ToggleSource::Hotkey);
                    let _ = proxy.send_event(UserEvent::HotkeyToggle);
                });
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = proxy.send_event(UserEvent::HotkeyToggle);
                }
            }
        }));

        // Optional tray icon + native right-click context menu routed through one MenuEvent handler.
        let (tray_icon, context_menu) = setup_menus(&self.proxy, self.config.show_menu_bar_icon);
        self.tray_icon = tray_icon;
        self.context_menu = context_menu;

        if self.start_hidden {
            #[cfg(target_os = "macos")]
            macos::hide();
            self.tabs.set_window_visible(false);
        } else {
            #[cfg(target_os = "macos")]
            macos::show();
            window.request_redraw();
        }

        self.gpu = Some(gpu);
        self.window = Some(window);

        #[cfg(target_os = "macos")]
        {
            self.detected_ctrl_cmd_swap = !self.config.ctrl_cmd_swap_prompt_dismissed
                && self.config.keymap_profile != KeymapProfile::LinuxSwapped
                && macos::has_ctrl_cmd_modifier_swap();
            if !self.config.onboarding_completed && self.detected_ctrl_cmd_swap {
                self.config
                    .apply_keymap_profile(KeymapProfile::LinuxSwapped);
            }
        }

        if !self.start_hidden && (!self.config.onboarding_completed || self.detected_ctrl_cmd_swap)
        {
            let onboarding = !self.config.onboarding_completed;
            self.open_settings_with_mode(event_loop, onboarding);
        }
    }

    fn is_window_visible(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            macos::is_visible()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    fn show_window(&mut self) {
        if self.tabs.is_empty() {
            let (cols, rows, cw, ch) = self.last_grid;
            if let Err(err) =
                self.tabs
                    .new_tab(cols, rows, cw, ch, &self.config, Arc::clone(&self.wakeup))
            {
                log::error!("Failed to spawn tab on show: {err}");
            }
        }
        #[cfg(target_os = "macos")]
        {
            macos::show();
        }
        self.tabs.set_window_visible(true);
        self.request_redraw();
    }

    fn hide_window(&mut self) {
        #[cfg(target_os = "macos")]
        macos::hide();
        self.on_window_hidden();
    }

    fn on_window_hidden(&mut self) {
        self.scroll_accum = 0.0;
        self.tabs.set_window_visible(false);
        self.tabs.snap_near_bottom_scroll();
        self.save_session_async();
    }

    fn spawn_session_op(&mut self, op: Option<SavedSession>, panes: Vec<PaneScrollback>) {
        let seq = self.session_save_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let latest = Arc::clone(&self.session_save_seq);
        let lock = Arc::clone(&self.session_save_lock);
        std::thread::spawn(move || {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if latest.load(Ordering::Acquire) != seq {
                return;
            }
            if let Err(err) = SavedSession::persist(op.as_ref(), panes) {
                log::warn!("Failed to update session file: {err}");
            }
        });
    }

    fn save_session_async(&mut self) {
        let (session, panes) = self.export_session();
        self.spawn_session_op(session, panes);
    }

    /// `None` when nothing should be restored next launch.
    fn export_session(&mut self) -> (Option<SavedSession>, Vec<PaneScrollback>) {
        if !self.config.restore_session || self.tabs.is_empty() {
            return (None, Vec::new());
        }
        let (session, panes) = self.tabs.export_session();
        if session.tabs.is_empty() {
            return (None, Vec::new());
        }
        (Some(session), panes)
    }

    fn save_session_sync(&mut self) {
        let _seq = self.session_save_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = Arc::clone(&self.session_save_lock);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (session, panes) = self.export_session();
        if let Err(err) = SavedSession::persist(session.as_ref(), panes) {
            log::warn!("Failed to save session: {err}");
        }
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn sync_visibility_and_prune(&mut self) {
        let was_split = self.tabs.is_active_split();
        if self.tabs.prune_exited() {
            if was_split != self.tabs.is_active_split() || self.tabs.is_empty() {
                self.dragging_selection = false;
                self.selection_pane = None;
                self.mouse_pressed_button = None;
                self.mouse_pressed_pane = None;
            }
            if self.tabs.is_empty() {
                if self.is_window_visible() {
                    self.hide_window();
                } else {
                    self.save_session_async();
                }
            }
        }

        let visible = self.is_window_visible();
        self.tabs.set_window_visible(visible);
        if visible && self.tabs.is_empty() {
            let (cols, rows, cw, ch) = self.last_grid;
            if let Err(err) =
                self.tabs
                    .new_tab(cols, rows, cw, ch, &self.config, Arc::clone(&self.wakeup))
            {
                log::error!("Failed to spawn tab: {err}");
            }
        }
    }

    fn spawn_new_tab(&mut self) {
        self.scroll_accum = 0.0;
        let (cols, rows, cw, ch) = self.last_grid;
        if let Err(err) =
            self.tabs
                .new_tab(cols, rows, cw, ch, &self.config, Arc::clone(&self.wakeup))
        {
            log::error!("Failed to open new tab: {err}");
        }
        self.request_redraw();
    }

    fn split_active_tab(&mut self) {
        self.scroll_accum = 0.0;
        let (split_cols, rows, cw, ch) = if let Some((layout, _, _, _)) = self.current_layout(true)
        {
            (layout.left.cols, layout.left.rows, layout.cw, layout.ch)
        } else {
            (
                (self.last_grid.0 / 2).max(10),
                self.last_grid.1,
                self.last_grid.2,
                self.last_grid.3,
            )
        };

        match self.tabs.split_active_tab(
            split_cols,
            rows,
            cw,
            ch,
            &self.config,
            Arc::clone(&self.wakeup),
        ) {
            Ok(true) => self.request_redraw(),
            Ok(false) => {}
            Err(err) => log::error!("Failed to split pane: {err}"),
        }
    }

    fn adjust_font_size(&mut self, delta: f32) {
        self.config.font_size = (self.config.font_size + delta).clamp(8.0, 36.0);
        if let Some(gpu) = &mut self.gpu {
            gpu.set_font(&self.config.font_family, self.config.font_size);
        }
        self.request_redraw();
    }

    fn reset_font_size(&mut self) {
        self.config.font_size = Config::default().font_size;
        if let Some(gpu) = &mut self.gpu {
            gpu.set_font(&self.config.font_family, self.config.font_size);
        }
        self.request_redraw();
    }

    fn handle_copy_action(&mut self) {
        let Some(tab) = self.tabs.active_tab_mut() else {
            return;
        };
        if let Some(text) = tab.selection_text() {
            #[cfg(target_os = "macos")]
            macos::clipboard_set(&text);
            tab.clear_selection();
            self.request_redraw();
        }
    }

    fn record_primary_selection(&mut self, text: Option<String>) {
        let Some(text) = text.filter(|s| !s.is_empty()) else {
            return;
        };
        #[cfg(target_os = "macos")]
        let count = macos::clipboard_change_count();
        #[cfg(not(target_os = "macos"))]
        let count = 0;
        self.primary_selection = Some((text, count));
    }

    fn paste_text(&mut self, text: &str) {
        if let Some(tab) = self.tabs.active_tab_mut() {
            let bracketed = tab.mode().contains(TermMode::BRACKETED_PASTE);
            tab.scroll_to_bottom();
            tab.clear_selection();
            tab.send_bytes(keymap::format_paste(text, bracketed));
            self.request_redraw();
        }
    }

    fn handle_paste_action(&mut self) {
        #[cfg(target_os = "macos")]
        let Some(text) = macos::clipboard_get() else {
            return;
        };
        #[cfg(not(target_os = "macos"))]
        let text = String::new();

        self.paste_text(&text);
    }

    fn handle_paste_selection(&mut self) {
        #[cfg(target_os = "macos")]
        let current_count = macos::clipboard_change_count();
        #[cfg(not(target_os = "macos"))]
        let current_count = 0;

        let primary = resolve_middle_click_paste(self.primary_selection.as_ref(), current_count)
            .map(str::to_owned);
        let text = primary.or_else(|| {
            #[cfg(target_os = "macos")]
            {
                macos::clipboard_get()
            }
            #[cfg(not(target_os = "macos"))]
            {
                None
            }
        });
        if let Some(text) = text {
            self.paste_text(&text);
        }
    }

    fn apply_context_action(&mut self, event_loop: &ActiveEventLoop, action: ContextAction) {
        match action {
            ContextAction::Copy => self.handle_copy_action(),
            ContextAction::Paste => self.handle_paste_action(),
            ContextAction::PasteSelection => self.handle_paste_selection(),
            ContextAction::ClearScrollback => {
                if let Some(tab) = self.tabs.active_tab_mut() {
                    tab.clear_scrollback();
                    self.request_redraw();
                }
            }
            ContextAction::NewTab => self.spawn_new_tab(),
            ContextAction::SplitRight => self.split_active_tab(),
            ContextAction::CloseTab => {
                self.scroll_accum = 0.0;
                self.tabs.close_active_pane_or_tab();
                if self.tabs.is_empty() {
                    self.hide_window();
                } else {
                    self.request_redraw();
                }
            }
            ContextAction::FontIncrease => self.adjust_font_size(1.0),
            ContextAction::FontDecrease => self.adjust_font_size(-1.0),
            ContextAction::FontReset => self.reset_font_size(),
            ContextAction::ToggleWindowMode => {
                #[cfg(target_os = "macos")]
                if macos::is_windowed() {
                    macos::set_windowed(false);
                    macos::show();
                } else {
                    macos::set_windowed(true);
                }
                self.request_redraw();
            }
            ContextAction::OpenSettings => self.toggle_settings(event_loop),
            ContextAction::Quit => event_loop.exit(),
        }
    }

    fn open_settings(&mut self, event_loop: &ActiveEventLoop) {
        self.open_settings_with_mode(event_loop, false);
    }

    fn open_settings_with_mode(&mut self, event_loop: &ActiveEventLoop, onboarding: bool) {
        if let Some(sw) = &self.settings_window {
            sw.focus();
            sw.request_redraw();
            return;
        }
        let Some(gpu) = &self.gpu else {
            return;
        };
        match SettingsWindow::new(event_loop, gpu, onboarding, self.detected_ctrl_cmd_swap) {
            Ok(sw) => {
                sw.focus();
                self.settings_window = Some(sw);
                self.request_redraw();
            }
            Err(err) => {
                log::warn!("Failed to open Settings window: {err}");
            }
        }
    }

    fn close_settings(&mut self) {
        self.cancel_hotkey_recording();
        #[cfg(target_os = "macos")]
        macos::close_font_panel();
        let mut needs_save = false;
        if !self.config.onboarding_completed {
            self.config.onboarding_completed = true;
            needs_save = true;
        }
        if self.detected_ctrl_cmd_swap && !self.config.ctrl_cmd_swap_prompt_dismissed {
            self.config.ctrl_cmd_swap_prompt_dismissed = true;
            self.detected_ctrl_cmd_swap = false;
            needs_save = true;
        }
        if needs_save {
            let _ = self.config.save();
        }
        self.settings_window = None;
        if let Some(w) = &self.window {
            w.focus_window();
        }
        self.request_redraw();
    }

    fn toggle_settings(&mut self, event_loop: &ActiveEventLoop) {
        if self.settings_window.is_some() {
            self.close_settings();
        } else {
            self.open_settings(event_loop);
        }
    }

    fn begin_hotkey_recording(&mut self) {
        if let (Some(mgr), Some(old)) = (&self.hotkey_manager, self.registered_hotkey.take()) {
            let _ = mgr.unregister(old);
        }
        self.active_hotkey_id.store(NO_HOTKEY_ID, Ordering::Release);
        self.recording_hotkey = true;
        if let Some(sw) = &mut self.settings_window {
            sw.set_status("Press desired key or combo (Esc cancels)");
            sw.request_redraw();
        }
    }

    fn cancel_hotkey_recording(&mut self) {
        if !self.recording_hotkey {
            return;
        }
        self.recording_hotkey = false;
        self.registered_hotkey = register_hotkey_from_config(
            self.hotkey_manager.as_ref(),
            self.config.hotkey.as_deref(),
            &self.active_hotkey_id,
        );
        if let Some(sw) = &mut self.settings_window {
            sw.set_status("Hotkey recording cancelled");
            sw.request_redraw();
        }
    }

    fn apply_recorded_hotkey(&mut self, spec: String) {
        self.recording_hotkey = false;
        if let (Some(mgr), Some(old)) = (&self.hotkey_manager, self.registered_hotkey.take()) {
            let _ = mgr.unregister(old);
        }
        self.active_hotkey_id.store(NO_HOTKEY_ID, Ordering::Release);

        let status = if let Ok(hk) = HotKey::from_str(&spec) {
            if let Some(mgr) = &self.hotkey_manager {
                match mgr.register(hk) {
                    Ok(()) => {
                        self.active_hotkey_id
                            .store(u64::from(hk.id()), Ordering::Release);
                        self.registered_hotkey = Some(hk);
                        self.config.hotkey = Some(spec.clone());
                        format!("Hotkey set to {spec}")
                    }
                    Err(err) => {
                        self.registered_hotkey = register_hotkey_from_config(
                            self.hotkey_manager.as_ref(),
                            self.config.hotkey.as_deref(),
                            &self.active_hotkey_id,
                        );
                        format!("Failed to bind {spec}: {err}")
                    }
                }
            } else {
                self.config.hotkey = Some(spec.clone());
                format!("Hotkey set to {spec}")
            }
        } else {
            self.registered_hotkey = register_hotkey_from_config(
                self.hotkey_manager.as_ref(),
                self.config.hotkey.as_deref(),
                &self.active_hotkey_id,
            );
            format!("Unsupported hotkey '{spec}'")
        };

        if let Some(sw) = &mut self.settings_window {
            sw.set_status(status);
            sw.request_redraw();
        }
    }

    fn clear_hotkey(&mut self) {
        self.recording_hotkey = false;
        if let (Some(mgr), Some(old)) = (&self.hotkey_manager, self.registered_hotkey.take()) {
            let _ = mgr.unregister(old);
        }
        self.active_hotkey_id.store(NO_HOTKEY_ID, Ordering::Release);
        self.config.hotkey = None;
        if let Some(sw) = &mut self.settings_window {
            sw.set_status("Global hotkey cleared");
            sw.request_redraw();
        }
    }

    fn apply_ui_action(&mut self, event_loop: &ActiveEventLoop, action: UiAction) {
        match action {
            UiAction::SelectTab(idx) => {
                self.scroll_accum = 0.0;
                self.tabs.select_tab(idx);
                self.request_redraw();
            }
            UiAction::CloseTab(idx) => {
                self.scroll_accum = 0.0;
                self.tabs.close_tab(idx);
                if self.tabs.is_empty() {
                    self.hide_window();
                } else {
                    self.request_redraw();
                }
            }
            UiAction::NewTab => self.spawn_new_tab(),
            UiAction::ToggleSettings => self.toggle_settings(event_loop),
            UiAction::HideWindow => self.hide_window(),
            UiAction::ScrollToBottom(side) => {
                if let Some(tab) = self.tabs.active_pane_mut(side) {
                    tab.scroll_to_bottom();
                    self.request_redraw();
                }
            }
        }
    }

    fn apply_settings_action(&mut self, action: SettingsAction) {
        match action {
            SettingsAction::OpenFontPanel => {
                #[cfg(target_os = "macos")]
                {
                    let proxy = self.proxy.clone();
                    macos::open_font_panel(
                        &self.config.font_family,
                        self.config.font_size,
                        move |family, size| {
                            let _ = proxy.send_event(UserEvent::FontSelected { family, size });
                        },
                    );
                }
            }
            SettingsAction::OpenKeyboardShortcuts => {
                #[cfg(target_os = "macos")]
                macos::hide();
                self.on_window_hidden();
                if let Some(sw) = &self.settings_window {
                    sw.set_floating(false);
                }
                #[cfg(target_os = "macos")]
                macos::open_keyboard_shortcuts_settings();
            }
            SettingsAction::FontChanged => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.set_font(&self.config.font_family, self.config.font_size);
                }
                self.request_redraw();
            }
            SettingsAction::HeightChanged => {
                #[cfg(target_os = "macos")]
                macos::set_height_ratio(self.config.height_ratio);
                self.request_redraw();
            }
            SettingsAction::TrayIconChanged => {
                if self.config.show_menu_bar_icon {
                    if self.tray_icon.is_none() {
                        self.tray_icon = create_tray_icon();
                    }
                } else {
                    self.tray_icon = None;
                }
            }
            SettingsAction::BeginHotkeyRecord => self.begin_hotkey_recording(),
            SettingsAction::CancelHotkeyRecord => self.cancel_hotkey_recording(),
            SettingsAction::ClearHotkey => self.clear_hotkey(),
            SettingsAction::SaveConfig => {
                #[cfg(target_os = "macos")]
                macos::set_height_ratio(self.config.height_ratio);
                self.config.onboarding_completed = true;
                if self.detected_ctrl_cmd_swap {
                    self.config.ctrl_cmd_swap_prompt_dismissed = true;
                    self.detected_ctrl_cmd_swap = false;
                }
                let msg = match self.config.save() {
                    Ok(()) => "Saved to ~/.config/bliq/config.toml".to_owned(),
                    Err(err) => format!("Save failed: {err}"),
                };
                if !self.config.restore_session {
                    self.spawn_session_op(None, Vec::new());
                }
                if let Some(sw) = &mut self.settings_window {
                    sw.set_status(msg);
                    sw.request_redraw();
                }
                self.request_redraw();
            }
            SettingsAction::Close => self.close_settings(),
        }
    }

    fn handle_settings_window_event(&mut self, event: &WindowEvent) {
        let Some(gpu) = &self.gpu else {
            return;
        };
        let Some(sw) = &mut self.settings_window else {
            return;
        };

        match sw.handle_window_event(event, gpu, self.recording_hotkey) {
            Some(SettingsWindowEvent::CloseRequested) => self.close_settings(),
            Some(SettingsWindowEvent::CancelHotkeyRecord) => self.cancel_hotkey_recording(),
            Some(SettingsWindowEvent::RecordedHotkey(spec)) => self.apply_recorded_hotkey(spec),
            Some(SettingsWindowEvent::RedrawRequested) => {
                let prev_opacity = self.config.opacity;
                let prev_scheme = self.config.color_scheme;
                let prev_restore_session = self.config.restore_session;
                let actions = sw.render(
                    gpu,
                    &mut self.config,
                    &self.available_shells,
                    self.recording_hotkey,
                );
                if self.config.color_scheme != prev_scheme {
                    self.tabs.set_color_scheme(self.config.color_scheme);
                }
                if prev_restore_session && !self.config.restore_session {
                    self.spawn_session_op(None, Vec::new());
                }
                if (self.config.opacity - prev_opacity).abs() > f32::EPSILON
                    || self.config.color_scheme != prev_scheme
                {
                    self.request_redraw();
                }
                for action in actions {
                    self.apply_settings_action(action);
                }
            }
            None => {}
        }
    }

    fn handle_key_event(&mut self, event_loop: &ActiveEventLoop, event: &winit::event::KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }

        let mods = to_keymap_mods(self.modifiers);
        let is_named = matches!(event.logical_key, WinitKey::Named(_));

        if mods.ctrl || mods.cmd || is_named {
            let Some(mapped_key) = map_winit_key(&event.logical_key) else {
                return;
            };
            let (term_mode, has_selection) = self.tabs.active_tab().map_or_else(
                || (TermKeyMode::default(), false),
                |tab| {
                    let m = tab.mode();
                    (
                        TermKeyMode {
                            app_cursor: m.contains(TermMode::APP_CURSOR),
                            bracketed_paste: m.contains(TermMode::BRACKETED_PASTE),
                            alt_screen: m.contains(TermMode::ALT_SCREEN),
                        },
                        tab.has_selection(),
                    )
                },
            );
            let opts = KeymapOptions {
                cmd_c_sends_sigint_without_selection: self
                    .config
                    .cmd_c_sends_sigint_without_selection,
                keymap_profile: self.config.keymap_profile,
            };

            match keymap::translate_key(mapped_key, mods, term_mode, has_selection, opts) {
                KeyAction::SendBytes(bytes) => {
                    if let Some(tab) = self.tabs.active_tab_mut() {
                        tab.scroll_to_bottom();
                        tab.clear_selection();
                        tab.send_bytes(bytes);
                    }
                }
                KeyAction::NewTab => self.spawn_new_tab(),
                KeyAction::SplitRight => self.split_active_tab(),
                KeyAction::FocusLeftPane => {
                    if self.tabs.focus_pane(PaneSide::Left) {
                        self.scroll_accum = 0.0;
                        self.request_redraw();
                    }
                }
                KeyAction::FocusRightPane => {
                    if self.tabs.focus_pane(PaneSide::Right) {
                        self.scroll_accum = 0.0;
                        self.request_redraw();
                    }
                }
                KeyAction::CloseTab => {
                    self.scroll_accum = 0.0;
                    self.tabs.close_active_pane_or_tab();
                    if self.tabs.is_empty() {
                        self.hide_window();
                    } else {
                        self.request_redraw();
                    }
                }
                KeyAction::NextTab => {
                    self.scroll_accum = 0.0;
                    self.tabs.next_tab();
                    self.request_redraw();
                }
                KeyAction::PrevTab => {
                    self.scroll_accum = 0.0;
                    self.tabs.prev_tab();
                    self.request_redraw();
                }
                KeyAction::SelectTab(idx) => {
                    self.scroll_accum = 0.0;
                    self.tabs.select_tab(idx);
                    self.request_redraw();
                }
                KeyAction::ScrollPageUp => {
                    let rows = i32::from(self.last_grid.1.saturating_sub(2).max(1));
                    if let Some(tab) = self.tabs.active_tab_mut() {
                        tab.scroll_lines(rows);
                        self.request_redraw();
                    }
                }
                KeyAction::ScrollPageDown => {
                    let rows = i32::from(self.last_grid.1.saturating_sub(2).max(1));
                    if let Some(tab) = self.tabs.active_tab_mut() {
                        tab.scroll_lines(-rows);
                        self.request_redraw();
                    }
                }
                KeyAction::ScrollLines(delta) => {
                    if let Some(tab) = self.tabs.active_tab_mut() {
                        tab.scroll_lines(delta);
                        self.request_redraw();
                    }
                }
                KeyAction::Copy => self.handle_copy_action(),
                KeyAction::Paste => self.handle_paste_action(),
                KeyAction::ClearScrollback => {
                    if let Some(tab) = self.tabs.active_tab_mut() {
                        tab.clear_scrollback();
                        self.request_redraw();
                    }
                }
                KeyAction::HideWindow => self.hide_window(),
                KeyAction::FontSizeIncrease => self.adjust_font_size(1.0),
                KeyAction::FontSizeDecrease => self.adjust_font_size(-1.0),
                KeyAction::FontSizeReset => self.reset_font_size(),
                KeyAction::OpenSettings => self.toggle_settings(event_loop),
                KeyAction::None => {}
            }
            return;
        }

        if let Some(text) = &event.text
            && !text.is_empty()
            && let Some(tab) = self.tabs.active_tab_mut()
        {
            tab.scroll_to_bottom();
            tab.clear_selection();
            tab.send_bytes(text.as_bytes().to_vec());
        }
    }

    fn current_layout(&self, is_split: bool) -> Option<(ViewportLayout, f32, f32, f32)> {
        let gpu = self.gpu.as_ref()?;
        let metrics = gpu.metrics();
        let (surf_w, surf_h) = gpu.surface_size_px();
        let scale = gpu.scale_factor();
        let layout = compute_viewport_layout(surf_w, surf_h, scale, &metrics, is_split);
        Some((layout, metrics.cell_w, metrics.cell_h, scale))
    }

    fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        if !self.is_window_visible() {
            self.scroll_accum = 0.0;
            return;
        }
        let is_split = self.tabs.is_active_split();
        let Some((layout, cell_w, cell_h, _)) = self.current_layout(is_split) else {
            return;
        };
        let mods = to_keymap_mods(self.modifiers);
        let [px, py] = self.cursor_px;
        let in_terminal = py < layout.term_h;
        let hovered = layout.hit_pane(px);
        let (col, row, _) = px_to_pane_cell(&hovered, cell_w, cell_h, px, py);
        let Some(tab) = self.tabs.active_pane_mut(hovered.side) else {
            return;
        };
        let mode = tab.mode();
        let mouse_reporting = mode.intersects(TermMode::MOUSE_MODE) && !mods.shift;

        self.scroll_accum += wheel_steps(delta, cell_h);
        let lines = self.scroll_accum.trunc() as i32;
        if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.scroll_accum = 0.0;
        } else {
            self.scroll_accum -= lines as f32;
        }
        if lines == 0 {
            return;
        }

        if mouse_reporting {
            if in_terminal {
                let btn = if lines > 0 {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                };
                let sgr = mode.contains(TermMode::SGR_MOUSE);
                let steps = lines.unsigned_abs().min(16);
                let mut bytes = Vec::new();
                for _ in 0..steps {
                    bytes.extend_from_slice(&keymap::encode_mouse_event(
                        btn,
                        MouseEventKind::Press,
                        col,
                        row,
                        mods,
                        sgr,
                    ));
                }
                tab.send_bytes(bytes);
            }
        } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            tab.send_bytes(keymap::encode_alt_scroll(
                lines,
                mode.contains(TermMode::APP_CURSOR),
            ));
        } else {
            tab.scroll_lines(lines);
            self.request_redraw();
        }
    }

    fn handle_cursor_moved(&mut self, x: f32, y: f32) {
        self.cursor_px = [x, y];
        let is_split = self.tabs.is_active_split();
        let Some((layout, cell_w, cell_h, _)) = self.current_layout(is_split) else {
            return;
        };
        let in_terminal = y < layout.term_h;
        let hovered = layout.hit_pane(x);
        let mods = to_keymap_mods(self.modifiers);

        if self.dragging_selection {
            if let Some(w) = &self.window {
                w.set_cursor(if in_terminal {
                    CursorIcon::Text
                } else {
                    CursorIcon::Default
                });
            }
            let sel_side = self.selection_pane.unwrap_or(PaneSide::Left);
            let pane = layout.pane_rect_for(sel_side);
            let (col, row, side) = px_to_pane_cell(&pane, cell_w, cell_h, x, y);
            if self.selection_anchor != Some((col, row, side))
                && let Some(tab) = self.tabs.active_pane_mut(sel_side)
            {
                self.selection_dragged = true;
                tab.update_selection(col, row, side);
                self.request_redraw();
            }
            return;
        }

        let target_side = if self.mouse_pressed_button.is_some() {
            self.mouse_pressed_pane.unwrap_or(hovered.side)
        } else {
            hovered.side
        };
        let pane = layout.pane_rect_for(target_side);
        let (col, row, _side) = px_to_pane_cell(&pane, cell_w, cell_h, x, y);
        let Some(tab) = self.tabs.active_pane_mut(target_side) else {
            return;
        };
        let mode = tab.mode();
        let mouse_reporting = mode.intersects(TermMode::MOUSE_MODE) && !mods.shift;

        if let Some(w) = &self.window {
            let over_ui = self.hit_rects.iter().any(|r| r.contains(x, y));
            let icon = if in_terminal && over_ui {
                CursorIcon::Pointer
            } else if !in_terminal || mouse_reporting {
                CursorIcon::Default
            } else {
                CursorIcon::Text
            };
            w.set_cursor(icon);
        }

        if mouse_reporting {
            let sgr = mode.contains(TermMode::SGR_MOUSE);
            if let Some(held) = self.mouse_pressed_button {
                if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
                    && self.last_mouse_cell != Some((col, row))
                {
                    self.last_mouse_cell = Some((col, row));
                    tab.send_bytes(keymap::encode_mouse_event(
                        held,
                        MouseEventKind::Drag,
                        col,
                        row,
                        mods,
                        sgr,
                    ));
                }
            } else if mode.contains(TermMode::MOUSE_MOTION)
                && in_terminal
                && self.last_mouse_cell != Some((col, row))
            {
                self.last_mouse_cell = Some((col, row));
                tab.send_bytes(keymap::encode_mouse_event(
                    MouseButton::None,
                    MouseEventKind::Move,
                    col,
                    row,
                    mods,
                    sgr,
                ));
            }
        }
    }

    /// Shows the right-click menu with labels matching the current tab and window state.
    fn open_context_menu(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(ctx) = &self.context_menu {
            let is_split = self.tabs.is_active_split();
            ctx.split.set_enabled(!is_split);
            ctx.close
                .set_text(if is_split { "Close Pane" } else { "Close Tab" });
            ctx.window_mode.set_text(if macos::is_windowed() {
                "Show as Drop-Down"
            } else {
                "Show as Window"
            });
            self.in_context_menu = true;
            macos::show_context_menu(&ctx.menu);
            self.in_context_menu = false;
        }
    }

    fn handle_mouse_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: ElementState,
        button: WinitMouseButton,
    ) {
        let [px, py] = self.cursor_px;
        if state == ElementState::Pressed
            && button == WinitMouseButton::Left
            && let Some(action) = self
                .hit_rects
                .iter()
                .rev()
                .find(|r| r.contains(px, py))
                .map(|r| r.action)
        {
            self.apply_ui_action(event_loop, action);
            return;
        }

        let is_split = self.tabs.is_active_split();
        let Some((layout, cell_w, cell_h, _)) = self.current_layout(is_split) else {
            return;
        };
        let in_terminal = py < layout.term_h;
        if !in_terminal && state == ElementState::Pressed {
            // The tab bar never reports to the app, so right-click there always opens the menu.
            if button == WinitMouseButton::Right {
                self.open_context_menu();
            }
            return;
        }

        let hovered = layout.hit_pane(px);
        if state == ElementState::Pressed && in_terminal && self.tabs.focus_pane(hovered.side) {
            self.scroll_accum = 0.0;
            self.click_streak = 0;
            self.last_click_cell = None;
            self.request_redraw();
        }

        let mods = to_keymap_mods(self.modifiers);
        let mapped_btn = match button {
            WinitMouseButton::Left => MouseButton::Left,
            WinitMouseButton::Middle => MouseButton::Middle,
            WinitMouseButton::Right => MouseButton::Right,
            _ => return,
        };

        let target_side = match state {
            ElementState::Pressed => hovered.side,
            ElementState::Released => {
                if self.mouse_pressed_button.is_some() {
                    self.mouse_pressed_pane.unwrap_or(hovered.side)
                } else {
                    self.selection_pane.unwrap_or(hovered.side)
                }
            }
        };
        let pane = layout.pane_rect_for(target_side);
        let (col, row, side) = px_to_pane_cell(&pane, cell_w, cell_h, px, py);

        let Some(tab) = self.tabs.active_pane_mut(target_side) else {
            return;
        };
        let mode = tab.mode();
        let mouse_reporting = should_report_mouse_input(
            mode.intersects(TermMode::MOUSE_MODE),
            mods.shift,
            state == ElementState::Pressed,
            self.dragging_selection,
            self.mouse_pressed_button.is_some(),
        );
        let sgr = mode.contains(TermMode::SGR_MOUSE);

        if mouse_reporting {
            match state {
                ElementState::Pressed if in_terminal => {
                    self.mouse_pressed_button = Some(mapped_btn);
                    self.mouse_pressed_pane = Some(target_side);
                    self.last_mouse_cell = Some((col, row));
                    tab.send_bytes(keymap::encode_mouse_event(
                        mapped_btn,
                        MouseEventKind::Press,
                        col,
                        row,
                        mods,
                        sgr,
                    ));
                }
                ElementState::Released => {
                    if self.mouse_pressed_button == Some(mapped_btn) {
                        self.mouse_pressed_button = None;
                        self.mouse_pressed_pane = None;
                    }
                    self.last_mouse_cell = Some((col, row));
                    tab.send_bytes(keymap::encode_mouse_event(
                        mapped_btn,
                        MouseEventKind::Release,
                        col,
                        row,
                        mods,
                        sgr,
                    ));
                }
                ElementState::Pressed => {}
            }
            return;
        }

        if state == ElementState::Pressed && button == WinitMouseButton::Right && in_terminal {
            self.open_context_menu();
            return;
        }

        if state == ElementState::Pressed
            && button == WinitMouseButton::Middle
            && in_terminal
            && self.config.middle_click_paste
        {
            self.handle_paste_selection();
            return;
        }

        if button != WinitMouseButton::Left {
            return;
        }

        let mut selected_primary: Option<String> = None;
        match state {
            ElementState::Pressed if in_terminal => {
                let now = Instant::now();
                let same_cell = self.last_click_cell == Some((col, row))
                    && self
                        .last_click_at
                        .is_some_and(|t| now.duration_since(t) <= DOUBLE_CLICK_WINDOW);
                self.click_streak = if same_cell {
                    (self.click_streak % 3) + 1
                } else {
                    1
                };
                self.last_click_at = Some(now);
                self.last_click_cell = Some((col, row));

                match self.click_streak {
                    2 => {
                        self.dragging_selection = false;
                        self.selection_pane = None;
                        self.selection_anchor = None;
                        tab.start_selection(col, row, side, SelectionType::Semantic);
                        selected_primary = tab.selection_text();
                    }
                    3 => {
                        self.dragging_selection = false;
                        self.selection_pane = None;
                        self.selection_anchor = None;
                        tab.start_selection(col, row, side, SelectionType::Lines);
                        selected_primary = tab.selection_text();
                    }
                    _ => {
                        let sel_type = if mods.alt {
                            SelectionType::Block
                        } else {
                            SelectionType::Simple
                        };
                        self.dragging_selection = true;
                        self.selection_pane = Some(target_side);
                        self.selection_anchor = Some((col, row, side));
                        self.selection_dragged = false;
                        tab.start_selection(col, row, side, sel_type);
                    }
                }
                self.record_primary_selection(selected_primary);
                self.request_redraw();
            }
            ElementState::Released if self.dragging_selection => {
                self.dragging_selection = false;
                self.selection_pane = None;
                if self.selection_dragged {
                    selected_primary = tab.selection_text();
                } else {
                    tab.clear_selection();
                }
                self.selection_anchor = None;
                self.record_primary_selection(selected_primary);
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn render_frame(&mut self) {
        if !self.is_window_visible() && self.first_frame_done {
            return;
        }
        self.first_frame_done = true;

        let is_split = self.tabs.is_active_split();
        let (full_cols, layout, cell_w, cell_h, scale, surf_w, surf_h) = {
            let Some(gpu) = self.gpu.as_ref() else {
                return;
            };
            let metrics = gpu.metrics();
            let (surf_w, surf_h) = gpu.surface_size_px();
            let scale = gpu.scale_factor();
            let full = compute_viewport_layout(surf_w, surf_h, scale, &metrics, false);
            let layout = if is_split {
                compute_viewport_layout(surf_w, surf_h, scale, &metrics, true)
            } else {
                full
            };
            (
                full.left.cols,
                layout,
                metrics.cell_w,
                metrics.cell_h,
                scale,
                surf_w,
                surf_h,
            )
        };

        self.last_grid = (full_cols, layout.left.rows, layout.cw, layout.ch);
        self.tabs.resize_active_panes(
            layout.left.cols,
            layout.right.map(|r| r.cols),
            layout.left.rows,
            layout.cw,
            layout.ch,
        );

        let color_scheme = self.config.color_scheme;
        let pal = color_scheme.palette();
        let fg_default = triple_rgba(pal.fg, 1.0);
        let tab_active_bg = triple_rgba(pal.tab_active_bg, 1.0);
        let tab_inactive_bg = triple_rgba(pal.tab_inactive_bg, 1.0);
        let theme = PaneRenderTheme {
            palette: pal,
            fg_default,
            selection_bg: triple_rgba(pal.selection_bg, 0.38),
            cursor_color: triple_rgba(pal.cursor, 1.0),
            cursor_block_color: triple_rgba(pal.cursor_block, 0.55),
            scale,
            cell_w,
            cell_h,
            term_h: layout.term_h,
        };

        let Some((left_snap, right_snap, focused_side)) =
            self.tabs.active_panes_mut().map(|(l, r, f)| {
                (
                    l.snapshot(),
                    r.map(crate::terminal::TerminalTab::snapshot),
                    f,
                )
            })
        else {
            return;
        };

        let summaries = self.tabs.tab_summaries();
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };

        gpu.begin_frame();
        self.instances.clear();
        self.hit_rects.clear();

        // 1. Terminal pane(s).
        if let Some(pill) = render_pane(
            &mut self.instances,
            gpu,
            &left_snap,
            layout.left,
            focused_side == PaneSide::Left,
            is_split,
            &theme,
        ) {
            self.hit_rects.push(pill);
        }
        if let (Some(rsnap), Some(rrect)) = (right_snap.as_ref(), layout.right)
            && let Some(pill) = render_pane(
                &mut self.instances,
                gpu,
                rsnap,
                rrect,
                focused_side == PaneSide::Right,
                true,
                &theme,
            )
        {
            self.hit_rects.push(pill);
        }

        if let Some(divider_x) = layout.divider_x {
            GpuState::push_rect(
                &mut self.instances,
                divider_x,
                0.0,
                layout.divider_w,
                layout.term_h,
                triple_rgba(pal.tab_active_bg, 0.9),
            );
            let active_rect = layout.pane_rect_for(focused_side);
            let accent_h = (2.0 * scale).round().max(1.0);
            GpuState::push_rect(
                &mut self.instances,
                active_rect.outer_x,
                0.0,
                active_rect.outer_w,
                accent_h,
                triple_rgba(pal.selection_bg, 0.85),
            );
        }

        // 3. Bottom Yakuake tab bar.
        let alpha = self.config.opacity;
        let bar_y = surf_h as f32 - layout.tab_bar_h;
        GpuState::push_rect(
            &mut self.instances,
            0.0,
            bar_y,
            surf_w as f32,
            layout.tab_bar_h,
            triple_rgba(pal.tab_bar_bg, alpha),
        );

        let text_y = bar_y + ((layout.tab_bar_h - cell_h) * 0.5).floor();
        let btn_pad_x = (8.0 * scale).round();
        let btn_gap = (6.0 * scale).round();
        let btn_y = bar_y + (3.0 * scale).round();
        let btn_h = (layout.tab_bar_h - 6.0 * scale).max(cell_h);
        let mut cursor_x = (8.0 * scale).round();

        for (idx, summary) in summaries.iter().enumerate() {
            let label = match &summary.right_title {
                Some(right_title) => format!(
                    "{} │ {}",
                    truncate_title(&summary.title, 12),
                    truncate_title(right_title, 12)
                ),
                None => truncate_title(&summary.title, 26),
            };
            let close_extra = if summaries.len() > 1 {
                cell_w * 2.0
            } else {
                0.0
            };
            let tab_w = (label.chars().count() as f32) * cell_w + btn_pad_x * 2.0 + close_extra;
            let fill = if summary.is_active {
                tab_active_bg
            } else {
                tab_inactive_bg
            };
            let text_col = if summary.is_active {
                fg_default
            } else {
                TEXT_MUTED
            };

            GpuState::push_rect(&mut self.instances, cursor_x, btn_y, tab_w, btn_h, fill);
            gpu.push_text(
                &mut self.instances,
                &label,
                [cursor_x + btn_pad_x, text_y],
                summary.is_active,
                false,
                text_col,
            );
            self.hit_rects.push(HitRect {
                x: cursor_x,
                y: btn_y,
                w: tab_w - close_extra,
                h: btn_h,
                action: UiAction::SelectTab(idx),
            });

            if summaries.len() > 1 {
                let close_x = cursor_x + tab_w - close_extra - btn_pad_x * 0.3;
                gpu.push_text(
                    &mut self.instances,
                    "×",
                    [close_x, text_y],
                    false,
                    false,
                    TEXT_MUTED,
                );
                self.hit_rects.push(HitRect {
                    x: close_x - 2.0,
                    y: btn_y,
                    w: close_extra + btn_pad_x * 0.3,
                    h: btn_h,
                    action: UiAction::CloseTab(idx),
                });
            }

            cursor_x += tab_w + btn_gap;
        }

        // '+' new tab button
        let plus_w = cell_w + btn_pad_x * 1.5;
        GpuState::push_rect(
            &mut self.instances,
            cursor_x,
            btn_y,
            plus_w,
            btn_h,
            tab_inactive_bg,
        );
        gpu.push_text(
            &mut self.instances,
            "+",
            [cursor_x + btn_pad_x * 0.75, text_y],
            true,
            false,
            fg_default,
        );
        self.hit_rects.push(HitRect {
            x: cursor_x,
            y: btn_y,
            w: plus_w,
            h: btn_h,
            action: UiAction::NewTab,
        });

        // Right-aligned controls: ▲ Hide, ⚙ Settings
        let mut right_x = surf_w as f32 - (8.0 * scale).round();
        let hide_w = cell_w + btn_pad_x * 1.5;
        right_x -= hide_w;
        GpuState::push_rect(
            &mut self.instances,
            right_x,
            btn_y,
            hide_w,
            btn_h,
            tab_inactive_bg,
        );
        gpu.push_text(
            &mut self.instances,
            "▲",
            [right_x + btn_pad_x * 0.75, text_y],
            false,
            false,
            TEXT_MUTED,
        );
        self.hit_rects.push(HitRect {
            x: right_x,
            y: btn_y,
            w: hide_w,
            h: btn_h,
            action: UiAction::HideWindow,
        });

        right_x -= btn_gap;
        let settings_w = cell_w + btn_pad_x * 1.5;
        right_x -= settings_w;
        GpuState::push_rect(
            &mut self.instances,
            right_x,
            btn_y,
            settings_w,
            btn_h,
            if self.settings_window.is_some() {
                BTN_ACTIVE_BG
            } else {
                tab_inactive_bg
            },
        );
        gpu.push_text(
            &mut self.instances,
            "⚙",
            [right_x + btn_pad_x * 0.75, text_y],
            false,
            false,
            fg_default,
        );
        self.hit_rects.push(HitRect {
            x: right_x,
            y: btn_y,
            w: settings_w,
            h: btn_h,
            action: UiAction::ToggleSettings,
        });

        let bg_rgb = triple_rgb_f64(pal.bg);
        let clear = [
            bg_rgb[0] * f64::from(alpha),
            bg_rgb[1] * f64::from(alpha),
            bg_rgb[2] * f64::from(alpha),
            f64::from(alpha),
        ];
        let mut needs_redraw = false;
        match gpu.render(clear, &self.instances) {
            Ok(()) => {
                self.surface_retry_done = false;
            }
            // Hidden or not-yet-mapped window (`occlusionState` updates asynchronously after
            // `makeKeyAndOrderFront`): `WindowEvent::Occluded(false)` triggers the catch-up redraw.
            Err(wgpu::SurfaceStatus::Occluded) => {}
            Err(wgpu::SurfaceStatus::Outdated | wgpu::SurfaceStatus::Lost) => {
                gpu.reconfigure();
                if !self.surface_retry_done {
                    self.surface_retry_done = true;
                    needs_redraw = true;
                }
            }
            Err(err) => log::warn!("wgpu render skipped: {err:?}"),
        }
        if gpu.atlas_was_full() {
            if !self.atlas_retry_done {
                self.atlas_retry_done = true;
                needs_redraw = true;
            }
        } else {
            self.atlas_retry_done = false;
        }
        if needs_redraw {
            self.request_redraw();
        }
    }
}

impl ApplicationHandler<UserEvent> for QuakeApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            self.init_window_and_services(event_loop);
        }
    }

    /// Every exit path ends here (quit actions, `applicationWillTerminate`, signals), so the
    /// session is saved once. Skipped when startup failed before tabs existed, so a failed launch
    /// does not wipe the saved session.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            self.save_session_sync();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wakeup => {
                self.wakeup_pending.store(false, Ordering::Release);
                self.sync_visibility_and_prune();
                if self.is_window_visible() {
                    self.request_redraw();
                }
            }
            UserEvent::Ipc(cmd) => match cmd {
                IpcCommand::Toggle | IpcCommand::Show | IpcCommand::Hide => {
                    if !self.is_window_visible() {
                        self.on_window_hidden();
                    } else {
                        self.sync_visibility_and_prune();
                        self.request_redraw();
                    }
                }
                IpcCommand::NewTab => {
                    self.show_window();
                    self.spawn_new_tab();
                }
                IpcCommand::Quit => event_loop.exit(),
            },
            UserEvent::HotkeyToggle | UserEvent::TrayToggle => {
                if !self.is_window_visible() {
                    self.on_window_hidden();
                } else {
                    self.sync_visibility_and_prune();
                    self.request_redraw();
                }
            }
            UserEvent::TrayNewTab => {
                self.show_window();
                self.spawn_new_tab();
            }
            UserEvent::TraySettings => {
                self.show_window();
                self.open_settings(event_loop);
            }
            UserEvent::TrayQuit | UserEvent::Terminate => event_loop.exit(),
            UserEvent::ContextAction(action) => self.apply_context_action(event_loop, action),
            UserEvent::FontSelected { family, size } => {
                self.config.font_family = family;
                self.config.font_size = size;
                if let Some(gpu) = &mut self.gpu {
                    gpu.set_font(&self.config.font_family, self.config.font_size);
                }
                if let Some(sw) = &self.settings_window {
                    sw.request_redraw();
                }
                self.request_redraw();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .settings_window
            .as_ref()
            .is_some_and(|sw| sw.window_id() == window_id)
        {
            self.handle_settings_window_event(&event);
            return;
        }

        match event {
            // The close button exists only in window mode; it hides back to the drop-down.
            #[cfg(target_os = "macos")]
            WindowEvent::CloseRequested if macos::is_windowed() => self.hide_window(),
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(new_size) => {
                if let (Some(gpu), Some(w)) = (&mut self.gpu, &self.window) {
                    let scale = w.scale_factor() as f32;
                    gpu.resize(
                        new_size.width,
                        new_size.height,
                        scale,
                        &self.config.font_family,
                        self.config.font_size,
                    );
                    self.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(gpu) = &mut self.gpu {
                    let (w, h) = gpu.surface_size_px();
                    gpu.resize(
                        w,
                        h,
                        scale_factor as f32,
                        &self.config.font_family,
                        self.config.font_size,
                    );
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = new_mods.state();
            }
            WindowEvent::Occluded(false) | WindowEvent::Focused(true)
                if self.is_window_visible() =>
            {
                self.request_redraw();
            }
            WindowEvent::Focused(false) => {
                #[cfg(target_os = "macos")]
                if self.config.hide_on_focus_loss
                    && !macos::is_windowed()
                    && !self.in_context_menu
                    && self.settings_window.is_none()
                    && self.is_window_visible()
                    && macos::elapsed_since_show().is_some_and(|d| d > FOCUS_GRACE_PERIOD)
                    && !macos::is_key_window()
                {
                    self.hide_window();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_key_event(event_loop, &event);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.handle_cursor_moved(position.x as f32, position.y as f32);
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                self.handle_mouse_wheel(delta, phase);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input(event_loop, state, button);
            }
            WindowEvent::RedrawRequested => {
                self.sync_visibility_and_prune();
                self.render_frame();
            }
            _ => {}
        }
    }
}

fn render_pane(
    instances: &mut Vec<QuadInstance>,
    gpu: &mut GpuState,
    snapshot: &TerminalSnapshot,
    pane: PaneRect,
    is_focused: bool,
    is_split: bool,
    theme: &PaneRenderTheme,
) -> Option<HitRect> {
    let max_cols = usize::from(pane.cols);
    let max_rows = usize::from(pane.rows);

    for (row_idx, line) in snapshot.lines.iter().take(max_rows).enumerate() {
        let row_y = pane.y + (row_idx as f32) * theme.cell_h;
        let mut offset = 0usize;
        let mut col = 0usize;

        for run in &line.runs {
            let end = offset
                .saturating_add(run.byte_len as usize)
                .min(line.text.len());
            let Some(slice) = line.text.get(offset..end) else {
                offset = end;
                continue;
            };
            if col >= max_cols {
                offset = end;
                continue;
            }

            let run_start_col = col;
            let mut visible_cols = 0usize;
            for ch_val in slice.chars() {
                let w = UnicodeWidthChar::width(ch_val).unwrap_or(1).max(1);
                if run_start_col + visible_cols + w > max_cols {
                    break;
                }
                visible_cols = visible_cols.saturating_add(w);
            }

            if let Some(bg) = run.style.bg.resolve(theme.palette)
                && visible_cols > 0
            {
                let bx = pane.x + (run_start_col as f32) * theme.cell_w;
                let bw = (visible_cols as f32) * theme.cell_w;
                GpuState::push_rect(instances, bx, row_y, bw, theme.cell_h, rgb_to_rgba(bg, 1.0));
            }

            let fg = style_fg_rgba(&run.style, theme.fg_default, theme.palette);
            let mut char_col = run_start_col;
            for ch_val in slice.chars() {
                let w = UnicodeWidthChar::width(ch_val).unwrap_or(1).max(1);
                if char_col + w > max_cols {
                    break;
                }
                if ch_val != ' ' {
                    let gx = pane.x + (char_col as f32) * theme.cell_w;
                    if !GpuState::push_box_drawing(
                        instances,
                        ch_val,
                        [gx, row_y, theme.cell_w, theme.cell_h],
                        theme.scale,
                        fg,
                    ) {
                        gpu.push_glyph(
                            instances,
                            GlyphKey {
                                ch: ch_val,
                                bold: run.style.bold,
                                italic: run.style.italic,
                            },
                            gx,
                            row_y,
                            fg,
                        );
                    }
                }
                char_col = char_col.saturating_add(w);
            }

            if visible_cols > 0 && (run.style.underline || run.style.strikeout) {
                let lx = pane.x + (run_start_col as f32) * theme.cell_w;
                let lw = (visible_cols as f32) * theme.cell_w;
                let thick = theme.scale.max(1.0);
                if run.style.underline {
                    GpuState::push_rect(
                        instances,
                        lx,
                        row_y + theme.cell_h - thick - 1.0,
                        lw,
                        thick,
                        fg,
                    );
                }
                if run.style.strikeout {
                    GpuState::push_rect(
                        instances,
                        lx,
                        row_y + (theme.cell_h * 0.5).round(),
                        lw,
                        thick,
                        fg,
                    );
                }
            }

            col = col.saturating_add(visible_cols);
            offset = end;
        }

        if let Some(Some((start_col, end_col))) = snapshot.selection_ranges.get(row_idx)
            && *start_col < max_cols
        {
            let clamped_end = (*end_col).min(max_cols.saturating_sub(1));
            if clamped_end >= *start_col {
                let sx = pane.x + (*start_col as f32) * theme.cell_w;
                let sw = ((clamped_end - *start_col + 1) as f32) * theme.cell_w;
                GpuState::push_rect(instances, sx, row_y, sw, theme.cell_h, theme.selection_bg);
            }
        }
    }

    if let Some(cursor) = snapshot.cursor
        && cursor.col < max_cols
        && cursor.row < max_rows
        && cursor.shape != CursorShape::Hidden
    {
        let cx = pane.x + (cursor.col as f32) * theme.cell_w;
        let cy = pane.y + (cursor.row as f32) * theme.cell_h;
        let (shape, color) = if is_split && !is_focused {
            (
                CursorShape::HollowBlock,
                [TEXT_MUTED[0], TEXT_MUTED[1], TEXT_MUTED[2], 0.55],
            )
        } else {
            let c = if cursor.shape == CursorShape::Block {
                theme.cursor_block_color
            } else {
                theme.cursor_color
            };
            (cursor.shape, c)
        };
        push_cursor(
            instances,
            [cx, cy, theme.cell_w, theme.cell_h],
            theme.scale,
            shape,
            color,
        );
    }

    if snapshot.scroll_offset == 0 {
        return None;
    }

    let bar_w = (4.0 * theme.scale).round().max(2.0);
    let bar_margin = (2.0 * theme.scale).round().max(1.0);
    let bar_x = pane.outer_x + pane.outer_w - bar_w - bar_margin;
    let track_y = pane.y;
    let track_h = (theme.term_h - pane.y * 2.0).max(0.0);
    let total_history = snapshot.cold_lines.saturating_add(snapshot.hot_lines);
    if let Some((thumb_y, thumb_h)) = scrollbar_thumb_rect(
        track_y,
        track_h,
        theme.scale,
        snapshot.rows,
        total_history,
        snapshot.scroll_offset,
    ) {
        GpuState::push_rect(
            instances,
            bar_x,
            thumb_y,
            bar_w,
            thumb_h,
            triple_rgba(theme.palette.fg, 0.35),
        );
    }

    let label = format!("↓ +{}", snapshot.scroll_offset);
    let pad_x = (6.0 * theme.scale).round();
    let pad_y = (3.0 * theme.scale).round();
    let pill_w = (label.chars().count() as f32) * theme.cell_w + pad_x * 2.0;
    let pill_h = theme.cell_h + pad_y * 2.0;
    let pill_x = (bar_x - (6.0 * theme.scale).round() - pill_w)
        .max(pane.outer_x + (4.0 * theme.scale).round());
    let pill_y = (theme.term_h - pill_h - (6.0 * theme.scale).round()).max(pane.y);
    let accent_h = theme.scale.round().max(1.0);

    GpuState::push_rect(
        instances,
        pill_x,
        pill_y,
        pill_w,
        pill_h,
        triple_rgba(theme.palette.tab_active_bg, 0.92),
    );
    GpuState::push_rect(
        instances,
        pill_x,
        pill_y,
        pill_w,
        accent_h,
        triple_rgba(theme.palette.selection_bg, 0.85),
    );
    gpu.push_text(
        instances,
        &label,
        [pill_x + pad_x, pill_y + pad_y],
        true,
        false,
        theme.fg_default,
    );

    Some(HitRect {
        x: pill_x,
        y: pill_y,
        w: pill_w,
        h: pill_h,
        action: UiAction::ScrollToBottom(pane.side),
    })
}

fn scrollbar_thumb_rect(
    track_y: f32,
    track_h: f32,
    scale: f32,
    rows: usize,
    total_history: usize,
    scroll_offset: usize,
) -> Option<(f32, f32)> {
    if scroll_offset == 0 || total_history == 0 || track_h <= 0.0 {
        return None;
    }
    let total_lines = (total_history + rows).max(1) as f32;
    let visible_ratio = (rows as f32 / total_lines).clamp(0.0, 1.0);
    let min_thumb_h = (24.0 * scale).min(track_h);
    let thumb_h = (track_h * visible_ratio).max(min_thumb_h).min(track_h);
    let max_travel = (track_h - thumb_h).max(0.0);
    let frac_from_top = 1.0 - (scroll_offset.min(total_history) as f32 / total_history as f32);
    let thumb_y = track_y + max_travel * frac_from_top;
    Some((thumb_y, thumb_h))
}

fn push_cursor(
    instances: &mut Vec<QuadInstance>,
    [cx, cy, cell_w, cell_h]: [f32; 4],
    scale: f32,
    shape: CursorShape,
    color: [f32; 4],
) {
    let t = (2.0 * scale).round().max(1.0);
    match shape {
        CursorShape::Beam => {
            GpuState::push_rect(instances, cx, cy, t, cell_h, color);
        }
        CursorShape::Underline => {
            GpuState::push_rect(instances, cx, cy + cell_h - t, cell_w, t, color);
        }
        CursorShape::HollowBlock => {
            let b = scale.max(1.0);
            GpuState::push_rect(instances, cx, cy, cell_w, b, color);
            GpuState::push_rect(instances, cx, cy + cell_h - b, cell_w, b, color);
            GpuState::push_rect(instances, cx, cy, b, cell_h, color);
            GpuState::push_rect(instances, cx + cell_w - b, cy, b, cell_h, color);
        }
        CursorShape::Block => {
            GpuState::push_rect(instances, cx, cy, cell_w, cell_h, color);
        }
        CursorShape::Hidden => {}
    }
}

fn compute_viewport_layout(
    surf_w: u32,
    surf_h: u32,
    scale: f32,
    metrics: &CellMetrics,
    is_split: bool,
) -> ViewportLayout {
    let pad_x = (8.0 * scale).round();
    let pad_y = (6.0 * scale).round();
    let tab_bar_h = (metrics.cell_h + 10.0 * scale).round();
    let term_h = (surf_h as f32 - tab_bar_h).max(metrics.cell_h);
    let usable_h = (term_h - pad_y * 2.0).max(metrics.cell_h);
    let rows = (usable_h / metrics.cell_h).floor().max(2.0) as u16;
    let cw = metrics.cell_w.round().max(1.0) as u16;
    let ch = metrics.cell_h.round().max(1.0) as u16;
    let total_w = surf_w as f32;

    let make_pane = |side: PaneSide, outer_x: f32, outer_w: f32| {
        let usable_w = (outer_w - pad_x * 2.0).max(metrics.cell_w);
        let cols = (usable_w / metrics.cell_w).floor().max(10.0) as u16;
        PaneRect {
            side,
            outer_x,
            outer_w,
            x: outer_x + pad_x,
            y: pad_y,
            cols,
            rows,
        }
    };

    if !is_split {
        return ViewportLayout {
            left: make_pane(PaneSide::Left, 0.0, total_w),
            right: None,
            divider_x: None,
            divider_w: 0.0,
            term_h,
            tab_bar_h,
            cw,
            ch,
        };
    }

    let divider_w = scale.round().max(1.0);
    let left_outer_w = ((total_w - divider_w) * 0.5).floor().max(metrics.cell_w);
    let divider_x = left_outer_w;
    let right_outer_x = left_outer_w + divider_w;
    let right_outer_w = (total_w - right_outer_x).max(metrics.cell_w);

    ViewportLayout {
        left: make_pane(PaneSide::Left, 0.0, left_outer_w),
        right: Some(make_pane(PaneSide::Right, right_outer_x, right_outer_w)),
        divider_x: Some(divider_x),
        divider_w,
        term_h,
        tab_bar_h,
        cw,
        ch,
    }
}

fn px_to_pane_cell(
    pane: &PaneRect,
    cell_w: f32,
    cell_h: f32,
    px: f32,
    py: f32,
) -> (usize, usize, Side) {
    let rel_x = (px - pane.x).max(0.0);
    let rel_y = (py - pane.y).max(0.0);
    let max_col = usize::from(pane.cols.saturating_sub(1));
    let max_row = usize::from(pane.rows.saturating_sub(1));
    let col_f = rel_x / cell_w.max(1.0);
    let col = (col_f.floor() as usize).min(max_col);
    let row = ((rel_y / cell_h.max(1.0)).floor() as usize).min(max_row);
    let side = if col_f.fract() < 0.5 {
        Side::Left
    } else {
        Side::Right
    };
    (col, row, side)
}

fn style_fg_rgba(style: &CellStyle, fg_default: [f32; 4], palette: &ColorPalette) -> [f32; 4] {
    let fg_color = match style.fg {
        StoredColor::Ansi(idx @ 0..=7) if style.bold && !style.dim => StoredColor::Ansi(idx + 8),
        other => other,
    };
    let mut rgb = fg_color
        .resolve(palette)
        .map_or(fg_default, |c| rgb_to_rgba(c, 1.0));
    if style.bold && !style.dim && matches!(style.fg, StoredColor::Default | StoredColor::DefaultFg)
    {
        let bump = 24.0 / 255.0;
        rgb[0] = (rgb[0] + bump).min(1.0);
        rgb[1] = (rgb[1] + bump).min(1.0);
        rgb[2] = (rgb[2] + bump).min(1.0);
    }
    if style.dim {
        rgb[3] = 0.6;
    }
    rgb
}

fn triple_rgba([r, g, b]: [u8; 3], alpha: f32) -> [f32; 4] {
    [
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        alpha,
    ]
}

fn triple_rgb_f64([r, g, b]: [u8; 3]) -> [f64; 3] {
    [
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    ]
}

fn rgb_to_rgba(c: RgbColor, alpha: f32) -> [f32; 4] {
    [
        f32::from(c.r) / 255.0,
        f32::from(c.g) / 255.0,
        f32::from(c.b) / 255.0,
        alpha,
    ]
}

fn should_report_mouse_input(
    mouse_mode: bool,
    shift: bool,
    is_pressed: bool,
    dragging_selection: bool,
    mouse_pressed: bool,
) -> bool {
    if is_pressed {
        mouse_mode && !shift
    } else {
        !dragging_selection && (mouse_pressed || (mouse_mode && !shift))
    }
}

/// Converts a wheel delta into scroll steps: one line or event per notch, or pixel delta in cells.
fn wheel_steps(delta: MouseScrollDelta, cell_h: f32) -> f32 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => y,
        MouseScrollDelta::PixelDelta(pos) => pos.y as f32 / cell_h.max(1.0),
    }
}

fn resolve_middle_click_paste(
    primary: Option<&(String, isize)>,
    current_change_count: isize,
) -> Option<&str> {
    primary
        .filter(|(_, saved_count)| *saved_count == current_change_count)
        .map(|(text, _)| text.as_str())
}

fn truncate_title(title: &str, max_chars: usize) -> String {
    if title.chars().count() <= max_chars {
        return title.to_owned();
    }
    let mut out: String = title.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn to_keymap_mods(m: ModifiersState) -> Modifiers {
    Modifiers {
        ctrl: m.control_key(),
        alt: m.alt_key(),
        shift: m.shift_key(),
        cmd: m.super_key(),
    }
}

fn map_winit_key(key: &WinitKey) -> Option<Key> {
    match key {
        WinitKey::Named(named) => Some(match named {
            NamedKey::Enter => Key::Enter,
            NamedKey::Tab => Key::Tab,
            NamedKey::Backspace => Key::Backspace,
            NamedKey::Delete => Key::Delete,
            NamedKey::Escape => Key::Escape,
            NamedKey::ArrowUp => Key::Up,
            NamedKey::ArrowDown => Key::Down,
            NamedKey::ArrowLeft => Key::Left,
            NamedKey::ArrowRight => Key::Right,
            NamedKey::Home => Key::Home,
            NamedKey::End => Key::End,
            NamedKey::PageUp => Key::PageUp,
            NamedKey::PageDown => Key::PageDown,
            NamedKey::Insert => Key::Insert,
            NamedKey::Space => Key::Char(' '),
            NamedKey::F1 => Key::F(1),
            NamedKey::F2 => Key::F(2),
            NamedKey::F3 => Key::F(3),
            NamedKey::F4 => Key::F(4),
            NamedKey::F5 => Key::F(5),
            NamedKey::F6 => Key::F(6),
            NamedKey::F7 => Key::F(7),
            NamedKey::F8 => Key::F(8),
            NamedKey::F9 => Key::F(9),
            NamedKey::F10 => Key::F(10),
            NamedKey::F11 => Key::F(11),
            NamedKey::F12 => Key::F(12),
            _ => return None,
        }),
        WinitKey::Character(s) => s.chars().next().map(Key::Char),
        _ => None,
    }
}

/// Formats a `winit` key + modifiers into a `global-hotkey` specification string.
pub fn format_hotkey_spec(key: &WinitKey, mods: ModifiersState) -> Option<String> {
    let key_name: String = match key {
        WinitKey::Named(named) => match named {
            NamedKey::F1 => "F1",
            NamedKey::F2 => "F2",
            NamedKey::F3 => "F3",
            NamedKey::F4 => "F4",
            NamedKey::F5 => "F5",
            NamedKey::F6 => "F6",
            NamedKey::F7 => "F7",
            NamedKey::F8 => "F8",
            NamedKey::F9 => "F9",
            NamedKey::F10 => "F10",
            NamedKey::F11 => "F11",
            NamedKey::F12 => "F12",
            NamedKey::Space => "Space",
            NamedKey::Tab => "Tab",
            NamedKey::Enter => "Enter",
            NamedKey::Backspace => "Backspace",
            NamedKey::Delete => "Delete",
            NamedKey::Insert => "Insert",
            NamedKey::Home => "Home",
            NamedKey::End => "End",
            NamedKey::PageUp => "PageUp",
            NamedKey::PageDown => "PageDown",
            NamedKey::ArrowUp => "ArrowUp",
            NamedKey::ArrowDown => "ArrowDown",
            NamedKey::ArrowLeft => "ArrowLeft",
            NamedKey::ArrowRight => "ArrowRight",
            _ => return None,
        }
        .to_owned(),
        WinitKey::Character(s) => match s.chars().next()? {
            '`' | '~' => "Backquote".to_owned(),
            '-' | '_' => "Minus".to_owned(),
            '=' | '+' => "Equal".to_owned(),
            '[' | '{' => "BracketLeft".to_owned(),
            ']' | '}' => "BracketRight".to_owned(),
            '\\' | '|' => "Backslash".to_owned(),
            ';' | ':' => "Semicolon".to_owned(),
            '\'' | '"' => "Quote".to_owned(),
            ',' | '<' => "Comma".to_owned(),
            '.' | '>' => "Period".to_owned(),
            '/' | '?' => "Slash".to_owned(),
            c @ '0'..='9' => c.to_string(),
            c if c.is_ascii_alphabetic() => c.to_ascii_uppercase().to_string(),
            _ => return None,
        },
        _ => return None,
    };

    let mut parts = Vec::with_capacity(5);
    if mods.control_key() {
        parts.push("Ctrl");
    }
    if mods.alt_key() {
        parts.push("Alt");
    }
    if mods.shift_key() {
        parts.push("Shift");
    }
    if mods.super_key() {
        parts.push("Cmd");
    }
    parts.push(&key_name);
    Some(parts.join("+"))
}

fn register_hotkey_from_config(
    manager: Option<&GlobalHotKeyManager>,
    spec: Option<&str>,
    active_id: &Arc<AtomicU64>,
) -> Option<HotKey> {
    let mgr = manager?;
    let spec = spec.map(str::trim).filter(|s| !s.is_empty())?;
    let hotkey = match HotKey::from_str(spec) {
        Ok(hk) => hk,
        Err(err) => {
            log::warn!("Invalid hotkey '{spec}': {err}");
            return None;
        }
    };
    if let Err(err) = mgr.register(hotkey) {
        log::warn!("Failed to register global hotkey '{spec}': {err}");
        return None;
    }
    active_id.store(u64::from(hotkey.id()), Ordering::Release);
    Some(hotkey)
}

fn create_tray_icon() -> Option<TrayIcon> {
    let tray_toggle = MenuItem::with_id(TRAY_TOGGLE_ID, "Toggle Terminal", true, None);
    let tray_new_tab = MenuItem::with_id(TRAY_NEW_TAB_ID, "New Tab", true, None);
    let tray_settings = MenuItem::with_id(TRAY_SETTINGS_ID, "Settings…", true, None);
    let tray_quit = MenuItem::with_id(TRAY_QUIT_ID, "Quit bliq", true, None);

    let tray_menu = Menu::new();
    tray_menu
        .append_items(&[
            &tray_toggle,
            &tray_new_tab,
            &tray_settings,
            &PredefinedMenuItem::separator(),
            &tray_quit,
        ])
        .ok()?;
    #[cfg(target_os = "macos")]
    macos::set_menu_symbols(&tray_menu);

    TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_title(">_")
        .with_tooltip("bliq")
        .build()
        .map_err(|err| log::warn!("Failed to create tray icon: {err}"))
        .ok()
}

fn setup_menus(
    proxy: &EventLoopProxy<UserEvent>,
    show_tray: bool,
) -> (Option<TrayIcon>, Option<ContextMenu>) {
    let tray_icon = show_tray.then(create_tray_icon).flatten();

    let ctx_copy = MenuItem::new("Copy", true, None);
    let ctx_paste = MenuItem::new("Paste", true, None);
    // Middle-click paste for trackpads, which have no middle button.
    let ctx_paste_sel = MenuItem::new("Paste Selection", true, None);
    let ctx_clear = MenuItem::new("Clear Scrollback", true, None);
    let ctx_new_tab = MenuItem::new("New Tab", true, None);
    let ctx_split = MenuItem::new("Split Pane", true, None);
    // Relabelled to "Close Pane" / "Close Tab" right before the menu opens.
    let ctx_close_tab = MenuItem::new("Close Tab", true, None);
    let ctx_font_inc = MenuItem::new("Increase Font Size", true, None);
    let ctx_font_dec = MenuItem::new("Decrease Font Size", true, None);
    let ctx_font_rst = MenuItem::new("Reset Font Size", true, None);
    // Relabelled to "Show as Window" / "Show as Drop-Down" right before the menu opens.
    let ctx_window_mode = MenuItem::new("Show as Window", true, None);
    let ctx_settings = MenuItem::new("Settings…", true, None);
    let ctx_quit = MenuItem::new("Quit bliq", true, None);

    let c_copy_id = ctx_copy.id().clone();
    let c_paste_id = ctx_paste.id().clone();
    let c_paste_sel_id = ctx_paste_sel.id().clone();
    let c_clear_id = ctx_clear.id().clone();
    let c_new_id = ctx_new_tab.id().clone();
    let c_split_id = ctx_split.id().clone();
    let c_close_id = ctx_close_tab.id().clone();
    let c_finc_id = ctx_font_inc.id().clone();
    let c_fdec_id = ctx_font_dec.id().clone();
    let c_frst_id = ctx_font_rst.id().clone();
    let c_window_id = ctx_window_mode.id().clone();
    let c_set_id = ctx_settings.id().clone();
    let c_quit_id = ctx_quit.id().clone();

    let context_menu = Menu::new();
    let context_menu = if context_menu
        .append_items(&[
            &ctx_copy,
            &ctx_paste,
            &ctx_paste_sel,
            &ctx_clear,
            &PredefinedMenuItem::separator(),
            &ctx_new_tab,
            &ctx_split,
            &ctx_close_tab,
            &PredefinedMenuItem::separator(),
            &ctx_font_inc,
            &ctx_font_dec,
            &ctx_font_rst,
            &PredefinedMenuItem::separator(),
            &ctx_window_mode,
            &ctx_settings,
            &PredefinedMenuItem::separator(),
            &ctx_quit,
        ])
        .is_ok()
    {
        Some(ContextMenu {
            menu: context_menu,
            split: ctx_split.clone(),
            close: ctx_close_tab.clone(),
            window_mode: ctx_window_mode.clone(),
        })
    } else {
        None
    };

    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
        if ev.id.as_ref() == TRAY_TOGGLE_ID {
            #[cfg(target_os = "macos")]
            macos::dispatch_main({
                let p = menu_proxy.clone();
                move || {
                    macos::toggle_from(macos::ToggleSource::Ui);
                    let _ = p.send_event(UserEvent::TrayToggle);
                }
            });
        } else if ev.id.as_ref() == TRAY_NEW_TAB_ID {
            #[cfg(target_os = "macos")]
            macos::dispatch_main({
                let p = menu_proxy.clone();
                move || {
                    macos::show();
                    let _ = p.send_event(UserEvent::TrayNewTab);
                }
            });
        } else if ev.id.as_ref() == TRAY_SETTINGS_ID {
            #[cfg(target_os = "macos")]
            macos::dispatch_main({
                let p = menu_proxy.clone();
                move || {
                    macos::show();
                    let _ = p.send_event(UserEvent::TraySettings);
                }
            });
        } else if ev.id.as_ref() == TRAY_QUIT_ID {
            let _ = menu_proxy.send_event(UserEvent::TrayQuit);
        } else if ev.id == c_copy_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::Copy));
        } else if ev.id == c_paste_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::Paste));
        } else if ev.id == c_paste_sel_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::PasteSelection));
        } else if ev.id == c_clear_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::ClearScrollback));
        } else if ev.id == c_new_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::NewTab));
        } else if ev.id == c_split_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::SplitRight));
        } else if ev.id == c_close_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::CloseTab));
        } else if ev.id == c_finc_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::FontIncrease));
        } else if ev.id == c_fdec_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::FontDecrease));
        } else if ev.id == c_frst_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::FontReset));
        } else if ev.id == c_window_id {
            let _ =
                menu_proxy.send_event(UserEvent::ContextAction(ContextAction::ToggleWindowMode));
        } else if ev.id == c_set_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::OpenSettings));
        } else if ev.id == c_quit_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::Quit));
        }
    })));

    (tray_icon, context_menu)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ColorScheme;

    #[test]
    fn formatted_hotkeys_parse_via_global_hotkey() {
        let cases = [
            (
                WinitKey::Named(NamedKey::F12),
                ModifiersState::empty(),
                "F12",
            ),
            (
                WinitKey::Named(NamedKey::Space),
                ModifiersState::SUPER,
                "Cmd+Space",
            ),
            (
                WinitKey::Character("`".into()),
                ModifiersState::ALT,
                "Alt+Backquote",
            ),
            (
                WinitKey::Character("k".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                "Ctrl+Shift+K",
            ),
        ];
        for (key, mods, expected) in cases {
            let spec = format_hotkey_spec(&key, mods).expect("format hotkey");
            assert_eq!(spec, expected);
            HotKey::from_str(&spec).expect("valid global-hotkey spec");
        }
    }

    #[test]
    fn split_viewport_layout_partitions_and_maps_cells() {
        let metrics = CellMetrics {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 15.0,
        };
        let full = compute_viewport_layout(1000, 500, 1.0, &metrics, false);
        assert!(full.right.is_none());
        assert!(full.divider_x.is_none());
        assert_eq!(full.left.outer_x, 0.0);
        assert_eq!(full.left.outer_w, 1000.0);
        assert_eq!(full.left.cols, 98);

        let split = compute_viewport_layout(1000, 500, 1.0, &metrics, true);
        let right = split.right.expect("right pane");
        let div_x = split.divider_x.expect("divider");
        assert_eq!(split.left.outer_x, 0.0);
        assert!(split.left.outer_w <= div_x);
        assert!(right.outer_x >= div_x + split.divider_w);
        assert!(split.left.x + f32::from(split.left.cols) * metrics.cell_w <= div_x);
        assert!(right.x + f32::from(right.cols) * metrics.cell_w <= 1000.0);
        assert_eq!(split.left.rows, full.left.rows);
        assert_eq!(right.rows, full.left.rows);

        assert_eq!(split.hit_pane(10.0).side, PaneSide::Left);
        assert_eq!(split.hit_pane(div_x - 1.0).side, PaneSide::Left);
        assert_eq!(split.hit_pane(right.outer_x).side, PaneSide::Right);
        assert_eq!(split.hit_pane(999.0).side, PaneSide::Right);

        let (l_col, l_row, _) = px_to_pane_cell(
            &split.left,
            metrics.cell_w,
            metrics.cell_h,
            split.left.x + 25.0,
            split.left.y + 40.0,
        );
        assert_eq!((l_col, l_row), (2, 2));

        let (r_col, r_row, _) = px_to_pane_cell(
            &right,
            metrics.cell_w,
            metrics.cell_h,
            right.x + 15.0,
            right.y + 20.0,
        );
        assert_eq!((r_col, r_row), (1, 1));
    }

    #[test]
    fn middle_click_paste_prefers_fresh_primary_selection() {
        let primary = ("echo hello".to_owned(), 42);
        assert_eq!(
            resolve_middle_click_paste(Some(&primary), 42),
            Some("echo hello")
        );
        assert_eq!(resolve_middle_click_paste(Some(&primary), 43), None);
        assert_eq!(resolve_middle_click_paste(None, 42), None);
    }

    #[test]
    fn wheel_notch_sends_one_line_or_event_per_notch() {
        let up = MouseScrollDelta::LineDelta(0.0, 1.0);
        let down = MouseScrollDelta::LineDelta(0.0, -1.0);
        assert_eq!(wheel_steps(up, 20.0), 1.0);
        assert_eq!(wheel_steps(down, 20.0), -1.0);
        let pixels = MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(0.0, 40.0));
        assert_eq!(wheel_steps(pixels, 20.0), 2.0);
    }

    #[test]
    fn scrollbar_thumb_tracks_offset_and_hides_at_bottom() {
        assert_eq!(scrollbar_thumb_rect(10.0, 200.0, 1.0, 24, 100, 0), None);
        assert_eq!(scrollbar_thumb_rect(10.0, 200.0, 1.0, 24, 0, 5), None);

        let (top_y, top_h) =
            scrollbar_thumb_rect(10.0, 200.0, 1.0, 24, 100, 100).expect("thumb visible at top");
        assert_eq!(top_y, 10.0);
        assert!(top_h >= 24.0);

        let (mid_y, _) =
            scrollbar_thumb_rect(10.0, 200.0, 1.0, 24, 100, 50).expect("thumb visible mid-history");
        assert!(mid_y > top_y);

        // When new output arrives while scrolled up (both history and offset grow), the thumb rises and shrinks.
        let (before_y, before_h) =
            scrollbar_thumb_rect(10.0, 400.0, 1.0, 24, 200, 20).expect("thumb before output");
        let (after_y, after_h) =
            scrollbar_thumb_rect(10.0, 400.0, 1.0, 24, 400, 220).expect("thumb after output");
        assert!(after_y < before_y);
        assert!(after_h < before_h);
    }

    #[test]
    fn mouse_reporting_keeps_active_drag_and_press_consistent() {
        assert!(should_report_mouse_input(true, false, true, false, false));
        assert!(!should_report_mouse_input(true, true, true, false, false));
        // Releasing Shift before releasing mouse button during Shift+drag still completes selection.
        assert!(!should_report_mouse_input(true, false, false, true, false));
        // Pressing Shift mid-drag in a TUI still delivers the matching release event to the TUI.
        assert!(should_report_mouse_input(true, true, false, false, true));
    }

    #[test]
    fn bold_promotes_standard_ansi_colors_to_bright_variants() {
        let fg_default = [0.5, 0.5, 0.5, 1.0];
        for scheme in [ColorScheme::MacosTerminal, ColorScheme::Iterm2] {
            let palette = scheme.palette();
            let bold_blue = CellStyle {
                fg: StoredColor::Ansi(4),
                bold: true,
                ..CellStyle::default()
            };
            assert_eq!(
                style_fg_rgba(&bold_blue, fg_default, palette),
                triple_rgba(palette.ansi_16[12], 1.0)
            );

            let normal_blue = CellStyle {
                fg: StoredColor::Ansi(4),
                bold: false,
                ..CellStyle::default()
            };
            assert_eq!(
                style_fg_rgba(&normal_blue, fg_default, palette),
                triple_rgba(palette.ansi_16[4], 1.0)
            );

            let bold_dim_blue = CellStyle {
                fg: StoredColor::Ansi(4),
                bold: true,
                dim: true,
                ..CellStyle::default()
            };
            let mut expected_dim_blue = triple_rgba(palette.ansi_16[4], 1.0);
            expected_dim_blue[3] = 0.6;
            assert_eq!(
                style_fg_rgba(&bold_dim_blue, fg_default, palette),
                expected_dim_blue
            );

            let bold_bright_blue = CellStyle {
                fg: StoredColor::Ansi(12),
                bold: true,
                ..CellStyle::default()
            };
            assert_eq!(
                style_fg_rgba(&bold_bright_blue, fg_default, palette),
                triple_rgba(palette.ansi_16[12], 1.0)
            );
        }

        let bold_default = CellStyle {
            fg: StoredColor::Default,
            bold: true,
            ..CellStyle::default()
        };
        let bump = 24.0 / 255.0;
        assert_eq!(
            style_fg_rgba(
                &bold_default,
                fg_default,
                ColorScheme::MacosTerminal.palette()
            ),
            [
                (fg_default[0] + bump).min(1.0),
                (fg_default[1] + bump).min(1.0),
                (fg_default[2] + bump).min(1.0),
                1.0,
            ]
        );
    }
}
