//! Pure `winit 0.30` + `wgpu 30` (Metal) event loop, input handler, and GPU UI renderer.

mod input;
mod mouse;
mod render;

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::index::Side;
use alacritty_terminal::term::TermMode;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

use crate::config::{self, Config, KeymapProfile};
use crate::gpu::{GpuState, QuadInstance};
use crate::ipc::{self, IpcCommand, IpcListenerGuard};
use crate::keymap::{self, MouseButton};
#[cfg(target_os = "macos")]
use crate::platform;
use crate::session::{PaneScrollback, SavedSession};
use crate::settings_ui::{SettingsAction, SettingsWindow, SettingsWindowEvent};
use crate::terminal::{
    BELL_CLEAR_DELAY, DetectedLink, MAX_SEARCH_MATCHES, MouseRescueChoice, NotifyCallback,
    PaneSide, SearchMatch, SearchResults, SpawnGrid, TabManager, TerminalNotification, TerminalTab,
    WakeupCallback, search_cold_snapshot,
};

pub use input::format_hotkey_spec;
use mouse::resolve_middle_click_paste;
use render::compute_viewport_layout;

const FOCUS_GRACE_PERIOD: Duration = Duration::from_millis(250);
const NOTIFICATION_COOLDOWN: Duration = Duration::from_secs(3);
const NO_HOTKEY_ID: u64 = u64::MAX;

const TRAY_TOGGLE_ID: &str = "tray_toggle";
const TRAY_NEW_TAB_ID: &str = "tray_new_tab";
const TRAY_SETTINGS_ID: &str = "tray_settings";
const TRAY_QUIT_ID: &str = "tray_quit";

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
    SearchCompleted {
        seq: u64,
        results: SearchResults,
        jump_if_empty: bool,
    },
    TerminalNotify(TerminalNotification),
    MouseRescueResponse {
        pane_id: u64,
        choice: MouseRescueChoice,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum ContextAction {
    Copy,
    Paste,
    PasteSelection,
    ClearScrollback,
    Find,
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
    SearchOlder,
    SearchNewer,
    CloseSearch,
    SearchNoop,
    ConfirmClose,
    CancelClose,
    ClosePromptNoop,
}

#[derive(Debug, Clone, Copy)]
enum CloseTarget {
    ActivePaneOrTab,
    Tab(usize),
}

struct PendingClose {
    target: CloseTarget,
    process: String,
    is_pane: bool,
}

struct SearchState {
    active: bool,
    query: String,
    matches: Vec<SearchMatch>,
    truncated: bool,
    /// Match cap for the current search; stepping past a truncated result raises it tenfold.
    limit: usize,
    /// Match to stay on while a widened search is still delivering its (async) older results.
    keep_current: Option<usize>,
    current: usize,
    pane_side: PaneSide,
    tab_generation: u64,
    /// Pane the search was opened in; switching to any other pane closes the search.
    pane_id: Option<u64>,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            active: false,
            query: String::new(),
            matches: Vec::new(),
            truncated: false,
            limit: MAX_SEARCH_MATCHES,
            keep_current: None,
            current: 0,
            pane_side: PaneSide::Left,
            tab_generation: 0,
            pane_id: None,
        }
    }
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
    /// Pane and cursor offset inside the thumb while the scrollbar is being dragged.
    scrollbar_drag: Option<(PaneSide, f32)>,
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
    search: SearchState,
    search_seq: Arc<AtomicU64>,
    last_notification_at: Option<Instant>,
    hovered_link: Option<(PaneSide, DetectedLink)>,
    ime_preedit: String,
    last_ime_cursor_area: Option<([i32; 2], [u32; 2])>,
    pending_close: Option<PendingClose>,
    settings_window: Option<SettingsWindow>,
    recording_hotkey: bool,
    detected_ctrl_cmd_swap: bool,
    available_shells: Vec<String>,
    in_context_menu: bool,
    mouse_rescue_open: bool,
    first_frame_done: bool,
    atlas_retry_done: bool,
    surface_retry_done: bool,
    started_at: Instant,
    next_progress_frame: Option<Instant>,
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

        let notify_proxy = proxy.clone();
        let on_notify: NotifyCallback = Arc::new(move |notif| {
            let _ = notify_proxy.send_event(UserEvent::TerminalNotify(notif));
        });

        let available_shells = config::available_shells();
        let tabs = TabManager::new(config.color_scheme, on_notify);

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
            scrollbar_drag: None,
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
            search: SearchState::default(),
            search_seq: Arc::new(AtomicU64::new(0)),
            last_notification_at: None,
            hovered_link: None,
            ime_preedit: String::new(),
            last_ime_cursor_area: None,
            pending_close: None,
            settings_window: None,
            recording_hotkey: false,
            detected_ctrl_cmd_swap: false,
            available_shells,
            in_context_menu: false,
            mouse_rescue_open: false,
            first_frame_done: false,
            atlas_retry_done: false,
            surface_retry_done: false,
            started_at: Instant::now(),
            next_progress_frame: None,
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
        window.set_ime_allowed(true);

        #[cfg(target_os = "macos")]
        let _ = platform::init_from_window(&*window, self.config.height_ratio);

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
            platform::dispatch_main(move || {
                match cmd {
                    IpcCommand::Toggle => {
                        platform::toggle_from(platform::ToggleSource::Ipc);
                    }
                    IpcCommand::Show | IpcCommand::NewTab => {
                        platform::show();
                    }
                    IpcCommand::Hide => {
                        platform::hide();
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
                platform::dispatch_main(move || {
                    platform::toggle_from(platform::ToggleSource::Hotkey);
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
            platform::hide();
            self.tabs.set_window_visible(false);
        } else {
            #[cfg(target_os = "macos")]
            platform::show();
            window.request_redraw();
        }

        self.gpu = Some(gpu);
        self.window = Some(window);

        #[cfg(target_os = "macos")]
        {
            self.detected_ctrl_cmd_swap = !self.config.ctrl_cmd_swap_prompt_dismissed
                && self.config.keymap_profile != KeymapProfile::LinuxSwapped
                && platform::has_ctrl_cmd_modifier_swap();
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
            platform::is_visible()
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
            platform::show();
        }
        self.tabs.set_window_visible(true);
        self.request_redraw();
    }

    fn hide_window(&mut self) {
        #[cfg(target_os = "macos")]
        platform::hide();
        self.on_window_hidden();
    }

    fn on_window_hidden(&mut self) {
        self.scroll_accum = 0.0;
        self.scrollbar_drag = None;
        self.hovered_link = None;
        self.ime_preedit.clear();
        self.pending_close = None;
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
        self.tabs.expire_bells();
        let was_split = self.tabs.is_active_split();
        if self.tabs.prune_exited() {
            if was_split != self.tabs.is_active_split() || self.tabs.is_empty() {
                self.dragging_selection = false;
                self.scrollbar_drag = None;
                self.selection_pane = None;
                self.mouse_pressed_button = None;
                self.mouse_pressed_pane = None;
                self.hovered_link = None;
                self.pending_close = None;
            }
            if self.tabs.is_empty() {
                if self.is_window_visible() {
                    self.hide_window();
                } else {
                    self.save_session_async();
                }
            }
            self.sync_search_pane();
            if self.search.active {
                self.refresh_search(false);
            }
        }

        let visible = self.is_window_visible();
        self.tabs.set_window_visible(visible);
        if self.tabs.take_bell_timer_needed() {
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(BELL_CLEAR_DELAY + Duration::from_millis(25));
                let _ = proxy.send_event(UserEvent::Wakeup);
            });
        }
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
        self.hovered_link = None;
        self.pending_close = None;
        let (cols, rows, cw, ch) = self.last_grid;
        if let Err(err) =
            self.tabs
                .new_tab(cols, rows, cw, ch, &self.config, Arc::clone(&self.wakeup))
        {
            log::error!("Failed to open new tab: {err}");
        }
        self.sync_search_pane();
        self.request_redraw();
    }

    fn split_active_tab(&mut self) {
        self.scroll_accum = 0.0;
        self.hovered_link = None;
        self.pending_close = None;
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
            Ok(true) => {
                self.sync_search_pane();
                self.request_redraw();
            }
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
            platform::clipboard_set(&text);
            tab.clear_selection();
            self.request_redraw();
        }
    }

    fn record_primary_selection(&mut self, text: Option<String>) {
        let Some(text) = text.filter(|s| !s.is_empty()) else {
            return;
        };
        #[cfg(target_os = "macos")]
        let count = platform::clipboard_change_count();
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
        let Some(text) = platform::clipboard_get() else {
            return;
        };
        #[cfg(not(target_os = "macos"))]
        let text = String::new();

        self.paste_text(&text);
    }

    fn handle_paste_selection(&mut self) {
        #[cfg(target_os = "macos")]
        let current_count = platform::clipboard_change_count();
        #[cfg(not(target_os = "macos"))]
        let current_count = 0;

        let primary = resolve_middle_click_paste(self.primary_selection.as_ref(), current_count)
            .map(str::to_owned);
        let text = primary.or_else(|| {
            #[cfg(target_os = "macos")]
            {
                platform::clipboard_get()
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
                    self.hovered_link = None;
                    if self.search.active {
                        self.refresh_search(false);
                    }
                    self.request_redraw();
                }
            }
            ContextAction::Find => self.open_search(),
            ContextAction::NewTab => self.spawn_new_tab(),
            ContextAction::SplitRight => self.split_active_tab(),
            ContextAction::CloseTab => self.request_close_active(),
            ContextAction::FontIncrease => self.adjust_font_size(1.0),
            ContextAction::FontDecrease => self.adjust_font_size(-1.0),
            ContextAction::FontReset => self.reset_font_size(),
            ContextAction::ToggleWindowMode => {
                #[cfg(target_os = "macos")]
                if platform::is_windowed() {
                    platform::set_windowed(false);
                    platform::show();
                } else {
                    platform::set_windowed(true);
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
        platform::close_font_panel();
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
                self.hovered_link = None;
                self.pending_close = None;
                self.tabs.select_tab(idx);
                self.sync_search_pane();
                self.request_redraw();
            }
            UiAction::CloseTab(idx) => self.request_close_tab(idx),
            UiAction::NewTab => self.spawn_new_tab(),
            UiAction::ToggleSettings => self.toggle_settings(event_loop),
            UiAction::HideWindow => self.hide_window(),
            UiAction::ScrollToBottom(side) => {
                if let Some(tab) = self.tabs.active_pane_mut(side) {
                    tab.scroll_to_bottom();
                    self.request_redraw();
                }
            }
            UiAction::SearchOlder => self.step_search(true),
            UiAction::SearchNewer => self.step_search(false),
            UiAction::CloseSearch => self.close_search(),
            UiAction::SearchNoop | UiAction::ClosePromptNoop => {}
            UiAction::ConfirmClose => self.confirm_pending_close(),
            UiAction::CancelClose => self.cancel_pending_close(),
        }
    }

    pub(super) fn request_close_active(&mut self) {
        if let Some(process) = self
            .tabs
            .active_tab()
            .and_then(TerminalTab::foreground_process)
        {
            self.pending_close = Some(PendingClose {
                target: CloseTarget::ActivePaneOrTab,
                process,
                is_pane: self.tabs.is_active_split(),
            });
            self.request_redraw();
        } else {
            self.execute_close(CloseTarget::ActivePaneOrTab);
        }
    }

    pub(super) fn request_close_tab(&mut self, idx: usize) {
        if let Some(process) = self.tabs.tab_foreground_process(idx) {
            self.pending_close = Some(PendingClose {
                target: CloseTarget::Tab(idx),
                process,
                is_pane: false,
            });
            self.request_redraw();
        } else {
            self.execute_close(CloseTarget::Tab(idx));
        }
    }

    pub(super) fn confirm_pending_close(&mut self) {
        if let Some(pending) = self.pending_close.take() {
            self.execute_close(pending.target);
        }
    }

    pub(super) fn cancel_pending_close(&mut self) {
        if self.pending_close.take().is_some() {
            self.request_redraw();
        }
    }

    pub(super) fn check_stuck_mouse_prompt(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if self.mouse_rescue_open
                || self.in_context_menu
                || self.pending_close.is_some()
                || !self.is_window_visible()
            {
                return;
            }
            let Some(pane_id) = self.tabs.take_active_mouse_rescue_trigger() else {
                return;
            };
            // Mark open before AppKit call so synchronous focus-loss re-entrancy won't hide.
            self.mouse_rescue_open = true;
            let proxy = self.proxy.clone();
            if !platform::show_mouse_rescue_sheet(move |choice| {
                let _ = proxy.send_event(UserEvent::MouseRescueResponse { pane_id, choice });
            }) {
                self.mouse_rescue_open = false;
                if let Some(tab) = self.tabs.pane_by_id(pane_id) {
                    tab.apply_mouse_rescue_response(MouseRescueChoice::Cancelled);
                }
            }
        }
    }

    fn execute_close(&mut self, target: CloseTarget) {
        self.scroll_accum = 0.0;
        self.hovered_link = None;
        self.ime_preedit.clear();
        self.pending_close = None;
        match target {
            CloseTarget::ActivePaneOrTab => self.tabs.close_active_pane_or_tab(),
            CloseTarget::Tab(idx) => self.tabs.close_tab(idx),
        }
        if self.tabs.is_empty() {
            self.hide_window();
        } else {
            self.sync_search_pane();
            if self.search.active {
                self.refresh_search(false);
            }
            self.request_redraw();
        }
    }

    pub(super) fn open_search(&mut self) {
        if let Some(tab) = self.tabs.active_tab_mut()
            && let Some(sel) = tab.selection_text()
        {
            let trimmed = sel.trim();
            if !trimmed.is_empty() && !trimmed.contains('\n') && trimmed.chars().count() <= 200 {
                self.search.query = trimmed.to_owned();
                tab.clear_selection();
            }
        }
        self.search.active = true;
        self.search.pane_id = self.tabs.active_tab().map(TerminalTab::id);
        self.refresh_search(true);
    }

    /// Closes the search when the active pane is no longer the one it was opened in.
    pub(super) fn sync_search_pane(&mut self) {
        let active = self.tabs.active_tab().map(TerminalTab::id);
        if should_close_search_for_pane(self.search.active, self.search.pane_id, active) {
            self.close_search();
        }
    }

    pub(super) fn close_search(&mut self) {
        self.search_seq.fetch_add(1, Ordering::AcqRel);
        self.search.active = false;
        self.search.pane_id = None;
        self.search.matches.clear();
        self.search.truncated = false;
        self.search.keep_current = None;
        self.request_redraw();
    }

    fn apply_search_results(&mut self, results: SearchResults, jump_to_first: bool) {
        self.search.matches = results.matches;
        self.search.truncated = results.truncated;
        self.search.tab_generation = results.generation;
        if self.search.matches.is_empty() {
            self.search.current = 0;
        } else if jump_to_first {
            self.search.current = 0;
            if let Some(m) = self.search.matches.first().copied()
                && let Some(tab) = self.tabs.active_tab_mut()
            {
                tab.scroll_to_global_line(m.global_line);
            }
        } else if let Some(keep) = self.search.keep_current {
            self.search.current = keep;
            if self.search.matches.len() > keep {
                self.search.keep_current = None;
            }
        } else if self.search.current >= self.search.matches.len() {
            self.search.current = 0;
        }
        self.request_redraw();
    }

    pub(super) fn refresh_search(&mut self, jump_to_first: bool) {
        if jump_to_first {
            self.search.keep_current = None;
            self.search.limit = MAX_SEARCH_MATCHES;
        }
        let seq = self.search_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let side = self.tabs.active_focused_side();
        let Some((results, cold_snap)) = self
            .tabs
            .active_tab()
            .map(|tab| tab.search_scrollback_hot(&self.search.query, self.search.limit))
        else {
            self.search.matches.clear();
            self.search.truncated = false;
            self.search.current = 0;
            self.request_redraw();
            return;
        };
        self.search.pane_side = side;
        self.apply_search_results(results, jump_to_first);

        if let Some(cold_snap) = cold_snap {
            let had_hot_matches = !self.search.matches.is_empty();
            let hot_results = SearchResults {
                matches: self.search.matches.clone(),
                truncated: self.search.truncated,
                generation: self.search.tab_generation,
            };
            let query = self.search.query.clone();
            let limit = self.search.limit;
            let latest = Arc::clone(&self.search_seq);
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                if let Some(results) =
                    search_cold_snapshot(&cold_snap, &query, hot_results, limit, &latest, seq)
                {
                    let _ = proxy.send_event(UserEvent::SearchCompleted {
                        seq,
                        results,
                        jump_if_empty: jump_to_first && !had_hot_matches,
                    });
                }
            });
        }
    }

    pub(super) fn step_search(&mut self, older: bool) {
        let side = self.tabs.active_focused_side();
        let gen_changed = self
            .tabs
            .active_tab()
            .is_some_and(|tab| tab.generation() != self.search.tab_generation);
        if gen_changed || side != self.search.pane_side {
            self.refresh_search(false);
        }
        let len = self.search.matches.len();
        if len == 0 {
            return;
        }
        // At the oldest found match of a capped search, "older" searches further instead of
        // wrapping; the larger result set stays on the same match, so the next press moves on.
        if older && self.search.truncated && self.search.current + 1 == len {
            self.search.limit = self.search.limit.saturating_mul(10);
            self.search.keep_current = Some(self.search.current);
            self.refresh_search(false);
            return;
        }
        self.search.current = if older {
            (self.search.current + 1) % len
        } else {
            (self.search.current + len - 1) % len
        };
        if let Some(m) = self.search.matches.get(self.search.current).copied()
            && let Some(tab) = self.tabs.active_tab_mut()
        {
            tab.scroll_to_global_line(m.global_line);
        }
        self.request_redraw();
    }

    fn apply_settings_action(&mut self, action: SettingsAction) {
        match action {
            SettingsAction::OpenFontPanel => {
                #[cfg(target_os = "macos")]
                {
                    let proxy = self.proxy.clone();
                    platform::open_font_panel(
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
                platform::hide();
                self.on_window_hidden();
                if let Some(sw) = &self.settings_window {
                    sw.set_floating(false);
                }
                #[cfg(target_os = "macos")]
                platform::open_keyboard_shortcuts_settings();
            }
            SettingsAction::FontChanged => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.set_font(&self.config.font_family, self.config.font_size);
                }
                self.request_redraw();
            }
            SettingsAction::HeightChanged => {
                #[cfg(target_os = "macos")]
                platform::set_height_ratio(self.config.height_ratio);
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
                platform::set_height_ratio(self.config.height_ratio);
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

    fn current_layout(&self, is_split: bool) -> Option<(ViewportLayout, f32, f32, f32)> {
        let gpu = self.gpu.as_ref()?;
        let metrics = gpu.metrics();
        let (surf_w, surf_h) = gpu.surface_size_px();
        let scale = gpu.scale_factor();
        let layout = compute_viewport_layout(surf_w, surf_h, scale, &metrics, is_split);
        Some((layout, metrics.cell_w, metrics.cell_h, scale))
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
                self.check_stuck_mouse_prompt();
                if self.is_window_visible() {
                    self.update_hovered_link();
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
            UserEvent::SearchCompleted {
                seq,
                results,
                jump_if_empty,
            } => {
                if !self.search.active || self.search_seq.load(Ordering::Acquire) != seq {
                    return;
                }
                self.apply_search_results(results, jump_if_empty);
            }
            UserEvent::TerminalNotify(notif) => {
                if self.is_window_visible() {
                    self.request_redraw();
                }
                #[cfg(target_os = "macos")]
                {
                    let unfocused = !self.is_window_visible() || !platform::is_key_window();
                    let cooldown_ok = self
                        .last_notification_at
                        .is_none_or(|t| t.elapsed() >= NOTIFICATION_COOLDOWN);
                    if self.config.notifications && unfocused && cooldown_ok {
                        self.last_notification_at = Some(Instant::now());
                        let subtitle = (!notif.title.is_empty()).then_some(notif.title.as_str());
                        let body = if notif.body.is_empty() {
                            "Terminal bell"
                        } else {
                            notif.body.as_str()
                        };
                        platform::send_notification("bliq", subtitle, body);
                    }
                }
                #[cfg(not(target_os = "macos"))]
                let _ = notif;
            }
            UserEvent::MouseRescueResponse { pane_id, choice } => {
                self.mouse_rescue_open = false;
                if let Some(tab) = self.tabs.pane_by_id(pane_id) {
                    tab.apply_mouse_rescue_response(choice);
                }
                if choice == MouseRescueChoice::Disable {
                    self.mouse_pressed_button = None;
                    self.mouse_pressed_pane = None;
                    self.last_mouse_cell = None;
                    self.update_hovered_link();
                    self.request_redraw();
                }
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
            WindowEvent::CloseRequested if platform::is_windowed() => self.hide_window(),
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
                self.update_hovered_link();
            }
            WindowEvent::Occluded(false) | WindowEvent::Focused(true)
                if self.is_window_visible() =>
            {
                self.request_redraw();
            }
            WindowEvent::Focused(false) => {
                self.scrollbar_drag = None;
                let mut needs_redraw = self.hovered_link.take().is_some();
                if !self.ime_preedit.is_empty() {
                    self.ime_preedit.clear();
                    needs_redraw = true;
                }
                if needs_redraw {
                    self.request_redraw();
                }
                #[cfg(target_os = "macos")]
                if self.config.hide_on_focus_loss
                    && !platform::is_windowed()
                    && !self.in_context_menu
                    && !self.mouse_rescue_open
                    && self.settings_window.is_none()
                    && self.is_window_visible()
                    && platform::elapsed_since_show().is_some_and(|d| d > FOCUS_GRACE_PERIOD)
                    && !platform::is_key_window()
                {
                    self.hide_window();
                }
            }
            WindowEvent::Ime(ime) => {
                self.handle_ime_event(ime);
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

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.is_window_visible() && self.tabs.has_indeterminate_progress() {
            let now = Instant::now();
            let frame_interval = Duration::from_millis(33);
            let deadline = match self.next_progress_frame {
                Some(next) if now < next => next,
                _ => {
                    self.request_redraw();
                    let next = now + frame_interval;
                    self.next_progress_frame = Some(next);
                    next
                }
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            self.next_progress_frame = None;
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

fn should_close_search_for_pane(
    search_active: bool,
    search_pane_id: Option<u64>,
    active_pane_id: Option<u64>,
) -> bool {
    search_active && active_pane_id != search_pane_id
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
    platform::set_menu_symbols(&tray_menu);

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
    let ctx_find = MenuItem::new("Find…", true, None);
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
    let c_find_id = ctx_find.id().clone();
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
            &ctx_find,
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
            platform::dispatch_main({
                let p = menu_proxy.clone();
                move || {
                    platform::toggle_from(platform::ToggleSource::Ui);
                    let _ = p.send_event(UserEvent::TrayToggle);
                }
            });
        } else if ev.id.as_ref() == TRAY_NEW_TAB_ID {
            #[cfg(target_os = "macos")]
            platform::dispatch_main({
                let p = menu_proxy.clone();
                move || {
                    platform::show();
                    let _ = p.send_event(UserEvent::TrayNewTab);
                }
            });
        } else if ev.id.as_ref() == TRAY_SETTINGS_ID {
            #[cfg(target_os = "macos")]
            platform::dispatch_main({
                let p = menu_proxy.clone();
                move || {
                    platform::show();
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
        } else if ev.id == c_find_id {
            let _ = menu_proxy.send_event(UserEvent::ContextAction(ContextAction::Find));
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

    #[test]
    fn search_closes_when_its_pane_is_no_longer_active() {
        // Same pane stays open; an inactive search never needs closing.
        assert!(!should_close_search_for_pane(true, Some(3), Some(3)));
        assert!(!should_close_search_for_pane(false, None, Some(7)));
        // Switching tabs/panes, opening a new tab, or closing the pane closes it.
        assert!(should_close_search_for_pane(true, Some(3), Some(7)));
        assert!(should_close_search_for_pane(true, Some(3), None));
    }
}
