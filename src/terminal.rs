use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::event::{Event as TermEvent, EventListener, OnResize, WindowSize};
use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Term, TermMode, viewport_to_point};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite, Pty};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use polling::{Event as PollEvent, Events, PollMode, Poller};

use crate::config::{ColorPalette, ColorScheme, Config};
use crate::scrollback::{
    CHUNK_SIZE, CellStyle, ColdScrollback, RgbColor, StoredColor, StoredLine, StyleRun,
};
use crate::session::{self, PaneScrollback, SavedSession, SavedTab};

const PTY_READ_WRITE_TOKEN: usize = 0;
const PTY_CHILD_EVENT_TOKEN: usize = 1;
const READ_CHUNK_SIZE: usize = 16 * 1024;
const MAX_READ_BATCH: usize = 64 * 1024;
const HARVEST_HEADROOM: usize = 20_000;
const EIO_ERRNO: i32 = 5;
const CLEAN_DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
pub const NEAR_BOTTOM_SNAP_LINES: usize = 5;
const NEAR_BOTTOM_SNAP_GRACE: Duration = Duration::from_millis(500);

const fn rgb_from_triple([r, g, b]: [u8; 3]) -> RgbColor {
    RgbColor { r, g, b }
}

const fn xterm_256_triple(idx: u8) -> [u8; 3] {
    const fn level(v: u8) -> u8 {
        if v == 0 { 0 } else { 55 + v * 40 }
    }
    if idx < 232 {
        let n = idx - 16;
        [level(n / 36), level((n / 6) % 6), level(n % 6)]
    } else {
        let gray = 8 + (idx - 232) * 10;
        [gray, gray, gray]
    }
}

fn palette_rgb_for_osc_index(index: usize, palette: &ColorPalette) -> [u8; 3] {
    if index == NamedColor::Foreground as usize {
        palette.fg
    } else if index == NamedColor::Background as usize {
        palette.bg
    } else if index == NamedColor::Cursor as usize {
        palette.cursor
    } else if let Some(&rgb) = palette.ansi_16.get(index) {
        rgb
    } else if let Ok(idx) = u8::try_from(index) {
        xterm_256_triple(idx)
    } else {
        palette.fg
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy)]
pub struct SpawnGrid {
    pub full_cols: u16,
    pub split_cols: u16,
    pub rows: u16,
    pub cell_w: u16,
    pub cell_h: u16,
}

#[derive(Debug, Clone)]
pub struct TabSummary {
    pub title: String,
    pub right_title: Option<String>,
    pub is_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotCursor {
    pub col: usize,
    pub row: usize,
    pub shape: CursorShape,
}

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub lines: Vec<StoredLine>,
    pub cols: usize,
    pub rows: usize,
    pub cursor: Option<SnapshotCursor>,
    pub selection_ranges: Vec<Option<(usize, usize)>>,
    pub mode: TermMode,
    pub cold_lines: usize,
    pub hot_lines: usize,
    pub scroll_offset: usize,
    pub title: String,
    pub exited: bool,
}

/// Resolves an `alacritty_terminal` color against the active palette, returning `None`
/// for unset default foreground/background colors so the UI theme applies.
pub fn resolve_color(color: Color, colors: &Colors, palette: &ColorPalette) -> Option<RgbColor> {
    resolve_stored_color(color, colors).resolve(palette)
}

/// Converts an `alacritty_terminal` color into a palette-independent `StoredColor`.
pub fn resolve_stored_color(color: Color, colors: &Colors) -> StoredColor {
    match color {
        Color::Spec(rgb) => StoredColor::Rgb(RgbColor {
            r: rgb.r,
            g: rgb.g,
            b: rgb.b,
        }),
        Color::Indexed(idx) => {
            if let Some(rgb) = colors[idx as usize] {
                return StoredColor::Rgb(RgbColor {
                    r: rgb.r,
                    g: rgb.g,
                    b: rgb.b,
                });
            }
            if idx < 16 {
                StoredColor::Ansi(idx)
            } else {
                StoredColor::Rgb(rgb_from_triple(xterm_256_triple(idx)))
            }
        }
        Color::Named(named) => {
            if let Some(rgb) = colors[named] {
                return StoredColor::Rgb(RgbColor {
                    r: rgb.r,
                    g: rgb.g,
                    b: rgb.b,
                });
            }
            match named {
                NamedColor::Foreground
                | NamedColor::Background
                | NamedColor::Cursor
                | NamedColor::BrightForeground
                | NamedColor::DimForeground => StoredColor::Default,
                NamedColor::DimBlack
                | NamedColor::DimRed
                | NamedColor::DimGreen
                | NamedColor::DimYellow
                | NamedColor::DimBlue
                | NamedColor::DimMagenta
                | NamedColor::DimCyan
                | NamedColor::DimWhite => {
                    let bright = named.to_bright();
                    if let Some(rgb) = colors[bright] {
                        return StoredColor::Rgb(RgbColor {
                            r: (u16::from(rgb.r) * 2 / 3) as u8,
                            g: (u16::from(rgb.g) * 2 / 3) as u8,
                            b: (u16::from(rgb.b) * 2 / 3) as u8,
                        });
                    }
                    u8::try_from(bright as usize)
                        .ok()
                        .filter(|&idx| idx < 16)
                        .map_or(StoredColor::Default, StoredColor::DimAnsi)
                }
                _ => u8::try_from(named as usize)
                    .ok()
                    .filter(|&idx| idx < 16)
                    .map_or(StoredColor::Default, StoredColor::Ansi),
            }
        }
    }
}

fn cell_style(cell: &Cell, colors: &Colors) -> CellStyle {
    let raw_fg = resolve_stored_color(cell.fg, colors);
    let raw_bg = resolve_stored_color(cell.bg, colors);
    let (fg, bg) = if cell.flags.contains(Flags::INVERSE) {
        (
            if raw_bg == StoredColor::Default {
                StoredColor::DefaultBg
            } else {
                raw_bg
            },
            if raw_fg == StoredColor::Default {
                StoredColor::DefaultFg
            } else {
                raw_fg
            },
        )
    } else {
        (raw_fg, raw_bg)
    };

    CellStyle {
        fg,
        bg,
        bold: cell.flags.contains(Flags::BOLD),
        italic: cell.flags.contains(Flags::ITALIC),
        underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
        dim: cell.flags.contains(Flags::DIM),
        strikeout: cell.flags.contains(Flags::STRIKEOUT),
    }
}

/// Converts a grid row into a compact `StoredLine` with coalesced style runs.
pub fn row_to_stored_line(row: &Row<Cell>, colors: &Colors) -> StoredLine {
    let wrapped = row
        .last()
        .is_some_and(|cell| cell.flags.contains(Flags::WRAPLINE));

    let end_len = if wrapped {
        row.len()
    } else {
        row.into_iter()
            .rposition(|cell| {
                cell.c != ' '
                    || cell.zerowidth().is_some_and(|zw| !zw.is_empty())
                    || cell
                        .flags
                        .intersects(Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
                    || resolve_stored_color(cell.bg, colors) != StoredColor::Default
            })
            .map_or(0, |idx| idx + 1)
    };

    let mut text = String::new();
    let mut runs: Vec<StyleRun> = Vec::new();

    for cell in row.into_iter().take(end_len) {
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }

        let style = cell_style(cell, colors);
        let start = text.len();
        text.push(cell.c);
        if let Some(zw) = cell.zerowidth() {
            for &ch in zw {
                text.push(ch);
            }
        }

        let byte_len = u32::try_from(text.len() - start).unwrap_or(u32::MAX);
        if byte_len > 0 {
            if let Some(last) = runs.last_mut()
                && last.style == style
            {
                last.byte_len = last.byte_len.saturating_add(byte_len);
            } else {
                runs.push(StyleRun { byte_len, style });
            }
        }
    }

    StoredLine {
        text,
        runs,
        wrapped,
    }
}

struct TabDimensions {
    cols: usize,
    rows: usize,
}

impl TabDimensions {
    fn new(cols: usize, rows: usize) -> Self {
        Self { cols, rows }
    }
}

impl Dimensions for TabDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

enum PtyCmd {
    Input(Vec<u8>),
    Resize(WindowSize),
    Shutdown,
}

/// Callback used by PTY threads to wake the GUI event loop on terminal updates.
pub type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct TabEventProxy {
    title: Arc<FairMutex<String>>,
    default_title: String,
    pty_tx: Sender<PtyCmd>,
    poller: Arc<Poller>,
    exited: Arc<AtomicBool>,
    wakeup: WakeupCallback,
    is_active_visible: Arc<AtomicBool>,
    color_scheme: Arc<AtomicU8>,
}

impl TabEventProxy {
    fn notify_ui(&self) {
        if self.is_active_visible.load(Ordering::Relaxed) {
            (self.wakeup)();
        }
    }
}

impl EventListener for TabEventProxy {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::Title(new_title) => {
                *self.title.lock() = if new_title.is_empty() {
                    self.default_title.clone()
                } else {
                    new_title
                };
                self.notify_ui();
            }
            TermEvent::ResetTitle => {
                *self.title.lock() = self.default_title.clone();
                self.notify_ui();
            }
            TermEvent::ColorRequest(index, formatter) => {
                let scheme = ColorScheme::from_u8(self.color_scheme.load(Ordering::Relaxed));
                let [r, g, b] = palette_rgb_for_osc_index(index, scheme.palette());
                let reply = formatter(Rgb { r, g, b });
                if !reply.is_empty() {
                    let _ = self.pty_tx.send(PtyCmd::Input(reply.into_bytes()));
                    let _ = self.poller.notify();
                }
            }
            TermEvent::PtyWrite(reply) => {
                if !reply.is_empty() {
                    let _ = self.pty_tx.send(PtyCmd::Input(reply.into_bytes()));
                    let _ = self.poller.notify();
                }
            }
            TermEvent::ClipboardStore(_, text) => {
                #[cfg(target_os = "macos")]
                crate::macos::dispatch_main(move || {
                    crate::macos::clipboard_set(&text);
                });
                #[cfg(not(target_os = "macos"))]
                let _ = text;
            }
            TermEvent::ChildExit(_) | TermEvent::Exit => {
                self.exited.store(true, Ordering::Release);
                self.notify_ui();
            }
            _ => {}
        }
    }
}

struct SharedTerminal {
    term: Term<TabEventProxy>,
    cold: ColdScrollback,
    scroll_offset: usize,
    last_scroll_up_at: Option<Instant>,
    /// Bumped on every output batch and scrollback clear; lets session saves skip unchanged panes.
    generation: u64,
}

pub struct TerminalTab {
    shared: Arc<FairMutex<SharedTerminal>>,
    pty_tx: Sender<PtyCmd>,
    poller: Arc<Poller>,
    title: Arc<FairMutex<String>>,
    child_pid: u32,
    #[cfg(target_os = "macos")]
    master_fd: i32,
    last_size: (u16, u16, u16, u16),
    exited: Arc<AtomicBool>,
    is_active_visible: Arc<AtomicBool>,
    /// This pane's file in `SavedSession::scrollback_dir`.
    scrollback_file: String,
    /// `SharedTerminal::generation` last written to `scrollback_file` (`u64::MAX`: never).
    saved_generation: Arc<AtomicU64>,
    _io_thread: Option<JoinHandle<()>>,
}

impl TerminalTab {
    /// Spawns a new PTY shell session and starts its background I/O & parser thread.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        id: u64,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
        cfg: &Config,
        wakeup: WakeupCallback,
        color_scheme: Arc<AtomicU8>,
    ) -> io::Result<Self> {
        Self::spawn_with_session(
            id,
            cols,
            rows,
            cell_w,
            cell_h,
            cfg,
            wakeup,
            color_scheme,
            None,
            None,
            None,
        )
    }

    /// Spawns a PTY shell session with optional restored working directory, saved scrollback file,
    /// and startup command.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_session(
        id: u64,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
        cfg: &Config,
        wakeup: WakeupCallback,
        color_scheme: Arc<AtomicU8>,
        working_dir: Option<PathBuf>,
        restored_scrollback: Option<String>,
        startup_cmd: Option<String>,
    ) -> io::Result<Self> {
        let cols = cols.max(2);
        let rows = rows.max(1);

        let shell_program = cfg
            .shell
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "/bin/zsh".to_owned());

        let default_title = Path::new(&shell_program)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Terminal")
            .to_owned();

        let shell_args = if should_pass_login_flag(&shell_program) {
            vec!["-l".to_owned()]
        } else {
            Vec::new()
        };

        let working_directory = working_dir
            .filter(|p| p.is_dir())
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|h| !h.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| std::env::current_dir().ok());

        let clean_env = build_clean_shell_env(std::env::vars(), &shell_program, &cfg.term_env);

        #[cfg(unix)]
        let (shell, env) = if !shell_program.contains('=') && Path::new("/usr/bin/env").exists() {
            let mut env_args = Vec::with_capacity(clean_env.len() + 2 + shell_args.len());
            env_args.push("-i".to_owned());
            for (k, v) in &clean_env {
                env_args.push(format!("{k}={v}"));
            }
            env_args.push(shell_program);
            env_args.extend(shell_args);
            (
                tty::Shell::new("/usr/bin/env".to_owned(), env_args),
                HashMap::new(),
            )
        } else {
            (
                tty::Shell::new(shell_program, shell_args),
                clean_env.into_iter().collect(),
            )
        };
        #[cfg(not(unix))]
        let (shell, env) = (
            tty::Shell::new(shell_program, shell_args),
            clean_env.into_iter().collect(),
        );

        let tty_opts = tty::Options {
            shell: Some(shell),
            working_directory,
            drain_on_exit: true,
            env,
        };

        let window_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: cell_w,
            cell_height: cell_h,
        };
        let pty = tty::new(&tty_opts, window_size, id)?;
        let child_pid = pty.child().id();
        #[cfg(target_os = "macos")]
        let master_fd = pty.file().as_raw_fd();

        let mut cold = ColdScrollback::new()?;
        let restored_path = restored_scrollback
            .as_deref()
            .and_then(SavedSession::scrollback_path);
        if let Some(path) = &restored_path
            && let Err(err) = cold.load_saved(path)
        {
            log::warn!("Failed to restore scrollback {}: {err}", path.display());
        }
        // A restored pane keeps its file: if the next write fails, the old content stays on disk
        // instead of being pruned as unreferenced.
        let scrollback_file = match (restored_scrollback, restored_path) {
            (Some(name), Some(_)) => name,
            _ => new_scrollback_file_name(id),
        };

        let poller = Arc::new(Poller::new()?);
        let (pty_tx, pty_rx) = mpsc::channel();
        if let Some(cmd) = startup_cmd
            && !cmd.is_empty()
        {
            // Pre-fill the prompt without trailing Enter so the user confirms before executing.
            let _ = pty_tx.send(PtyCmd::Input(cmd.into_bytes()));
        }
        let title = Arc::new(FairMutex::new(default_title.clone()));
        let exited = Arc::new(AtomicBool::new(false));
        let is_active_visible = Arc::new(AtomicBool::new(true));

        let proxy = TabEventProxy {
            title: Arc::clone(&title),
            default_title,
            pty_tx: pty_tx.clone(),
            poller: Arc::clone(&poller),
            exited: Arc::clone(&exited),
            wakeup: Arc::clone(&wakeup),
            is_active_visible: Arc::clone(&is_active_visible),
            color_scheme,
        };

        let hot_limit = cfg.hot_scrollback_lines;
        let term_config = alacritty_terminal::term::Config {
            scrolling_history: hot_limit.saturating_add(HARVEST_HEADROOM),
            ..Default::default()
        };
        let term = Term::new(
            term_config,
            &TabDimensions::new(cols as usize, rows as usize),
            proxy,
        );

        let shared = Arc::new(FairMutex::new(SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            generation: 0,
        }));

        let thread_shared = Arc::clone(&shared);
        let thread_poller = Arc::clone(&poller);
        let thread_exited = Arc::clone(&exited);
        let thread_visible = Arc::clone(&is_active_visible);

        let io_thread = thread::Builder::new()
            .name(format!("pty-io-{id}"))
            .spawn(move || {
                run_pty_loop(
                    pty,
                    pty_rx,
                    thread_poller,
                    thread_shared,
                    hot_limit,
                    thread_exited,
                    wakeup,
                    thread_visible,
                );
            })?;

        Ok(Self {
            shared,
            pty_tx,
            poller,
            title,
            child_pid,
            #[cfg(target_os = "macos")]
            master_fd,
            last_size: (cols, rows, cell_w, cell_h),
            exited,
            is_active_visible,
            scrollback_file,
            saved_generation: Arc::new(AtomicU64::new(u64::MAX)),
            _io_thread: Some(io_thread),
        })
    }

    pub fn send_bytes(&self, bytes: Vec<u8>) {
        if bytes.is_empty() || self.exited.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.pty_tx.send(PtyCmd::Input(bytes));
        let _ = self.poller.notify();
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let size = (cols, rows, cell_w, cell_h);
        if self.last_size == size {
            return;
        }
        self.last_size = size;

        let _ = self.pty_tx.send(PtyCmd::Resize(WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: cell_w,
            cell_height: cell_h,
        }));
        let _ = self.poller.notify();

        let mut state = self.shared.lock();
        state
            .term
            .resize(TabDimensions::new(cols as usize, rows as usize));
        clamp_scroll_offset(&mut state);
        state.generation = state.generation.wrapping_add(1);
    }

    pub fn scroll_lines(&mut self, delta: i32) {
        let mut state = self.shared.lock();
        if state.term.mode().contains(TermMode::ALT_SCREEN) {
            state.scroll_offset = 0;
            state.last_scroll_up_at = None;
            return;
        }

        let max_scroll = state.cold.total_lines() + state.term.grid().history_size();
        let next = if delta >= 0 {
            state
                .scroll_offset
                .saturating_add(delta as usize)
                .min(max_scroll)
        } else {
            state
                .scroll_offset
                .saturating_sub(delta.unsigned_abs() as usize)
        };

        if next != state.scroll_offset {
            if next > state.scroll_offset {
                state.last_scroll_up_at = Some(Instant::now());
            } else if next == 0 {
                state.last_scroll_up_at = None;
            }
            state.scroll_offset = next;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        let mut state = self.shared.lock();
        if state.scroll_offset != 0 {
            state.scroll_offset = 0;
        }
        state.last_scroll_up_at = None;
    }

    pub fn snap_near_bottom_scroll(&mut self) {
        let mut state = self.shared.lock();
        if state.scroll_offset > 0 && state.scroll_offset < NEAR_BOTTOM_SNAP_LINES {
            state.scroll_offset = 0;
            state.last_scroll_up_at = None;
        }
    }

    pub fn start_selection(&mut self, col: usize, row: usize, side: Side, ty: SelectionType) {
        let mut state = self.shared.lock();
        let point = clamp_viewport_point(&state, col, row);
        state.term.selection = Some(Selection::new(ty, point, side));
    }

    pub fn update_selection(&mut self, col: usize, row: usize, side: Side) {
        let mut state = self.shared.lock();
        let point = clamp_viewport_point(&state, col, row);
        if let Some(selection) = state.term.selection.as_mut() {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        let mut state = self.shared.lock();
        state.term.selection.take();
    }

    pub fn clear_scrollback(&mut self) {
        let mut state = self.shared.lock();
        state.cold.clear();
        state.term.grid_mut().clear_history();
        state.scroll_offset = 0;
        state.last_scroll_up_at = None;
        state.generation = state.generation.wrapping_add(1);
        drop(state);
        // Otherwise the alt-screen shortcut in `export_saved_tab` keeps the pre-clear file, and
        // cleared (possibly secret) history comes back after a restart.
        if let Some(path) = SavedSession::scrollback_path(&self.scrollback_file) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn has_selection(&self) -> bool {
        let state = self.shared.lock();
        state
            .term
            .selection
            .as_ref()
            .and_then(|sel| sel.to_range(&state.term))
            .is_some()
    }

    pub fn selection_text(&self) -> Option<String> {
        self.shared.lock().term.selection_to_string()
    }

    pub fn mode(&self) -> TermMode {
        *self.shared.lock().term.mode()
    }

    pub fn title(&self) -> String {
        self.title.lock().clone()
    }

    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn current_cwd(&self) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            (!self.exited())
                .then(|| crate::macos::process_cwd(self.child_pid))
                .flatten()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    pub fn set_active_visible(&self, visible: bool) {
        self.is_active_visible.store(visible, Ordering::Relaxed);
    }

    /// Captures a render-ready snapshot of the visible viewport without retaining the terminal lock.
    pub fn snapshot(&mut self) -> TerminalSnapshot {
        let mut state = self.shared.lock();
        let snap = build_snapshot(
            &mut state,
            self.title.lock().clone(),
            self.exited.load(Ordering::Acquire),
        );
        drop(state);
        snap
    }

    /// The pane's session entry, plus a scrollback snapshot unless its file already holds the
    /// current content.
    pub fn export_saved_tab(&mut self) -> (SavedTab, Option<PaneScrollback>) {
        let title = self.title();
        #[cfg(target_os = "macos")]
        let (cwd, ssh_command) = if !self.exited() {
            (
                crate::macos::process_cwd(self.child_pid),
                crate::macos::foreground_ssh_command(self.master_fd, self.child_pid),
            )
        } else {
            (None, None)
        };
        #[cfg(not(target_os = "macos"))]
        let (cwd, ssh_command) = (None, None);

        let state = self.shared.lock();
        let generation = state.generation;
        // The alt screen (vim, less, tmux) hides the primary grid and its hot history, so keep the
        // last primary-screen save rather than overwrite it with the full-screen app's frame.
        let alt_screen = state.term.mode().contains(TermMode::ALT_SCREEN);
        let on_disk = (alt_screen || self.saved_generation.load(Ordering::Acquire) == generation)
            && SavedSession::scrollback_path(&self.scrollback_file).is_some_and(|p| p.exists());
        let pane = if on_disk {
            None
        } else {
            let newer = if alt_screen {
                Vec::new()
            } else {
                hot_lines(&state.term)
            };
            match state.cold.snapshot(newer) {
                Ok(snapshot) => Some(PaneScrollback {
                    file: self.scrollback_file.clone(),
                    generation,
                    written: Arc::clone(&self.saved_generation),
                    snapshot,
                }),
                Err(err) => {
                    log::warn!("Failed to snapshot scrollback: {err}");
                    None
                }
            }
        };
        drop(state);

        let saved = SavedTab {
            title,
            cwd,
            ssh_command,
            scrollback_file: Some(self.scrollback_file.clone()),
            right_pane: None,
            right_focused: false,
        };
        (saved, pane)
    }
}

impl Drop for TerminalTab {
    fn drop(&mut self) {
        let _ = self.pty_tx.send(PtyCmd::Shutdown);
        let _ = self.poller.notify();
    }
}

struct TabSlot {
    left: TerminalTab,
    right: Option<TerminalTab>,
    focused: PaneSide,
}

impl TabSlot {
    fn single(left: TerminalTab) -> Self {
        Self {
            left,
            right: None,
            focused: PaneSide::Left,
        }
    }

    fn is_split(&self) -> bool {
        self.right.is_some()
    }

    fn focused_side(&self) -> PaneSide {
        if self.right.is_some() {
            self.focused
        } else {
            PaneSide::Left
        }
    }

    fn active_pane(&self) -> &TerminalTab {
        match self.focused_side() {
            PaneSide::Left => &self.left,
            PaneSide::Right => self.right.as_ref().unwrap_or(&self.left),
        }
    }

    fn active_pane_mut(&mut self) -> &mut TerminalTab {
        match self.focused_side() {
            PaneSide::Left => &mut self.left,
            PaneSide::Right => self.right.as_mut().unwrap_or(&mut self.left),
        }
    }

    fn pane_mut(&mut self, side: PaneSide) -> Option<&mut TerminalTab> {
        match side {
            PaneSide::Left => Some(&mut self.left),
            PaneSide::Right => self.right.as_mut(),
        }
    }

    fn focus(&mut self, side: PaneSide) -> bool {
        let target = match side {
            PaneSide::Left => PaneSide::Left,
            PaneSide::Right if self.right.is_some() => PaneSide::Right,
            PaneSide::Right => return false,
        };
        let changed = self.focused != target;
        self.focused = target;
        changed
    }

    fn set_active_visible(&self, visible: bool) {
        self.left.set_active_visible(visible);
        if let Some(right) = &self.right {
            right.set_active_visible(visible);
        }
    }

    /// Prunes exited panes inside this slot. Returns `(remove_slot, changed)`.
    fn prune_exited(&mut self) -> (bool, bool) {
        let left_exited = self.left.exited();
        let right_exited = self.right.as_ref().map(TerminalTab::exited);
        match (left_exited, right_exited) {
            (true, None | Some(true)) => (true, true),
            (false, None | Some(false)) => (false, false),
            (false, Some(true)) => {
                self.right = None;
                self.focused = PaneSide::Left;
                (false, true)
            }
            (true, Some(false)) => {
                if let Some(right) = self.right.take() {
                    self.left = right;
                    self.focused = PaneSide::Left;
                    (false, true)
                } else {
                    (true, true)
                }
            }
        }
    }
}

pub struct TabManager {
    tabs: Vec<TabSlot>,
    active: usize,
    next_id: u64,
    window_visible: bool,
    color_scheme: Arc<AtomicU8>,
}

impl Default for TabManager {
    fn default() -> Self {
        Self::new(ColorScheme::default())
    }
}

impl TabManager {
    pub fn new(scheme: ColorScheme) -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            window_visible: true,
            color_scheme: Arc::new(AtomicU8::new(scheme.to_u8())),
        }
    }

    pub fn set_color_scheme(&self, scheme: ColorScheme) {
        self.color_scheme.store(scheme.to_u8(), Ordering::Relaxed);
    }

    fn next_tab_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    pub fn new_tab(
        &mut self,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
        cfg: &Config,
        wakeup: WakeupCallback,
    ) -> io::Result<()> {
        let id = self.next_tab_id();
        let tab = TerminalTab::spawn(
            id,
            cols,
            rows,
            cell_w,
            cell_h,
            cfg,
            wakeup,
            Arc::clone(&self.color_scheme),
        )?;
        self.tabs.push(TabSlot::single(tab));
        self.active = self.tabs.len() - 1;
        self.sync_active_visibility();
        Ok(())
    }

    pub fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.tabs.remove(idx);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if idx < self.active {
            self.active -= 1;
        }
        self.sync_active_visibility();
    }

    pub fn close_active_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.close_tab(self.active);
        }
    }

    pub fn close_active_pane_or_tab(&mut self) {
        if let Some(slot) = self.tabs.get_mut(self.active)
            && slot.is_split()
        {
            match slot.focused_side() {
                PaneSide::Right => {
                    slot.right = None;
                    slot.focused = PaneSide::Left;
                }
                PaneSide::Left => {
                    if let Some(right) = slot.right.take() {
                        slot.left = right;
                        slot.focused = PaneSide::Left;
                    }
                }
            }
            self.sync_active_visibility();
            return;
        }
        self.close_active_tab();
    }

    pub fn is_active_split(&self) -> bool {
        self.tabs.get(self.active).is_some_and(TabSlot::is_split)
    }

    pub fn active_focused_side(&self) -> PaneSide {
        self.tabs
            .get(self.active)
            .map_or(PaneSide::Left, TabSlot::focused_side)
    }

    pub fn focus_pane(&mut self, side: PaneSide) -> bool {
        self.tabs
            .get_mut(self.active)
            .is_some_and(|slot| slot.focus(side))
    }

    pub fn split_active_tab(
        &mut self,
        split_cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
        cfg: &Config,
        wakeup: WakeupCallback,
    ) -> io::Result<bool> {
        let Some(slot) = self.tabs.get(self.active) else {
            return Ok(false);
        };
        if slot.is_split() {
            return Ok(false);
        }
        let cwd = slot.active_pane().current_cwd();
        let id = self.next_tab_id();
        let right = TerminalTab::spawn_with_session(
            id,
            split_cols,
            rows,
            cell_w,
            cell_h,
            cfg,
            wakeup,
            Arc::clone(&self.color_scheme),
            cwd,
            None,
            None,
        )?;
        if let Some(slot) = self.tabs.get_mut(self.active) {
            slot.left.resize(split_cols, rows, cell_w, cell_h);
            slot.right = Some(right);
            slot.focused = PaneSide::Right;
            self.sync_active_visibility();
            return Ok(true);
        }
        Ok(false)
    }

    pub fn active_tab(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active).map(TabSlot::active_pane)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.tabs.get_mut(self.active).map(TabSlot::active_pane_mut)
    }

    pub fn active_pane_mut(&mut self, side: PaneSide) -> Option<&mut TerminalTab> {
        self.tabs
            .get_mut(self.active)
            .and_then(|slot| slot.pane_mut(side))
    }

    pub fn active_panes_mut(
        &mut self,
    ) -> Option<(&mut TerminalTab, Option<&mut TerminalTab>, PaneSide)> {
        let slot = self.tabs.get_mut(self.active)?;
        let focused = slot.focused_side();
        Some((&mut slot.left, slot.right.as_mut(), focused))
    }

    pub fn next_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active = (self.active + 1) % self.tabs.len();
            self.sync_active_visibility();
        }
    }

    pub fn prev_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
            self.sync_active_visibility();
        }
    }

    pub fn select_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.active = idx;
            self.sync_active_visibility();
        }
    }

    pub fn set_window_visible(&mut self, visible: bool) {
        self.window_visible = visible;
        self.sync_active_visibility();
    }

    pub fn snap_near_bottom_scroll(&mut self) {
        for slot in &mut self.tabs {
            slot.left.snap_near_bottom_scroll();
            if let Some(right) = &mut slot.right {
                right.snap_near_bottom_scroll();
            }
        }
    }

    pub fn resize_active_panes(
        &mut self,
        left_cols: u16,
        right_cols: Option<u16>,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
    ) {
        if let Some(slot) = self.tabs.get_mut(self.active) {
            slot.left.resize(left_cols, rows, cell_w, cell_h);
            if let Some(right) = &mut slot.right {
                right.resize(right_cols.unwrap_or(left_cols), rows, cell_w, cell_h);
            }
        }
    }

    pub fn prune_exited(&mut self) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < self.tabs.len() {
            let (remove, slot_changed) = self
                .tabs
                .get_mut(i)
                .map_or((false, false), TabSlot::prune_exited);
            changed |= slot_changed;
            if remove {
                self.close_tab(i);
            } else {
                i += 1;
            }
        }
        if changed {
            self.sync_active_visibility();
        }
        changed
    }

    pub fn tab_summaries(&self) -> Vec<TabSummary> {
        self.tabs
            .iter()
            .enumerate()
            .map(|(idx, slot)| TabSummary {
                title: slot.left.title(),
                right_title: slot.right.as_ref().map(TerminalTab::title),
                is_active: idx == self.active,
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// The session plus snapshots of every pane whose scrollback changed since it was last saved.
    pub fn export_session(&mut self) -> (SavedSession, Vec<PaneScrollback>) {
        let mut tabs = Vec::new();
        let mut panes = Vec::new();
        let mut export = |tab: &mut TerminalTab| {
            let (saved, pane) = tab.export_saved_tab();
            panes.extend(pane);
            saved
        };
        let mut active_tab = 0usize;
        let mut exported_idx = 0usize;

        for (idx, slot) in self.tabs.iter_mut().enumerate() {
            let left_alive = !slot.left.exited();
            let right_alive = slot.right.as_ref().is_some_and(|r| !r.exited());
            let saved = match (left_alive, right_alive) {
                (false, false) => continue,
                (true, false) => export(&mut slot.left),
                (false, true) => {
                    let Some(right) = slot.right.as_mut() else {
                        continue;
                    };
                    export(right)
                }
                (true, true) => {
                    let mut left_saved = export(&mut slot.left);
                    if let Some(right) = slot.right.as_mut() {
                        left_saved.right_pane = Some(Box::new(export(right)));
                        left_saved.right_focused = slot.focused_side() == PaneSide::Right;
                    }
                    left_saved
                }
            };
            if idx == self.active {
                active_tab = exported_idx;
            }
            tabs.push(saved);
            exported_idx = exported_idx.saturating_add(1);
        }

        (SavedSession { active_tab, tabs }, panes)
    }

    fn spawn_from_saved(
        &mut self,
        saved: SavedTab,
        cols: u16,
        grid: SpawnGrid,
        cfg: &Config,
        wakeup: WakeupCallback,
    ) -> io::Result<TerminalTab> {
        let id = self.next_tab_id();
        let startup_cmd = if cfg.restore_ssh_sessions {
            saved
                .ssh_command
                .as_deref()
                .and_then(session::format_shell_command)
        } else {
            None
        };
        TerminalTab::spawn_with_session(
            id,
            cols,
            grid.rows,
            grid.cell_w,
            grid.cell_h,
            cfg,
            wakeup,
            Arc::clone(&self.color_scheme),
            saved.cwd,
            saved.scrollback_file,
            startup_cmd,
        )
    }

    pub fn restore_session(
        &mut self,
        saved: SavedSession,
        grid: SpawnGrid,
        cfg: &Config,
        wakeup: WakeupCallback,
    ) {
        for mut saved_tab in saved.tabs {
            let right_saved = saved_tab.right_pane.take();
            let right_focused = saved_tab.right_focused;
            let cols = if right_saved.is_some() {
                grid.split_cols
            } else {
                grid.full_cols
            };
            let title = saved_tab.title.clone();
            let mut left =
                match self.spawn_from_saved(saved_tab, cols, grid, cfg, Arc::clone(&wakeup)) {
                    Ok(tab) => tab,
                    Err(err) => {
                        log::warn!("Failed to restore tab '{title}': {err}");
                        continue;
                    }
                };

            if let Some(right_tab) = right_saved {
                let right_title = right_tab.title.clone();
                match self.spawn_from_saved(
                    *right_tab,
                    grid.split_cols,
                    grid,
                    cfg,
                    Arc::clone(&wakeup),
                ) {
                    Ok(right) => {
                        self.tabs.push(TabSlot {
                            left,
                            right: Some(right),
                            focused: if right_focused {
                                PaneSide::Right
                            } else {
                                PaneSide::Left
                            },
                        });
                    }
                    Err(err) => {
                        log::warn!("Failed to restore right pane '{right_title}': {err}");
                        left.resize(grid.full_cols, grid.rows, grid.cell_w, grid.cell_h);
                        self.tabs.push(TabSlot::single(left));
                    }
                }
            } else {
                self.tabs.push(TabSlot::single(left));
            }
        }

        if !self.tabs.is_empty() {
            self.active = saved.active_tab.min(self.tabs.len() - 1);
            self.sync_active_visibility();
        }
    }

    fn sync_active_visibility(&self) {
        for (idx, slot) in self.tabs.iter().enumerate() {
            slot.set_active_visible(self.window_visible && idx == self.active);
        }
    }
}

fn build_snapshot(state: &mut SharedTerminal, title: String, exited: bool) -> TerminalSnapshot {
    clamp_scroll_offset(state);

    let cols = state.term.columns();
    let rows = state.term.screen_lines();
    let mode = *state.term.mode();
    let hot_lines = state.term.grid().history_size();
    let cold_lines = if mode.contains(TermMode::ALT_SCREEN) {
        0
    } else {
        state.cold.total_lines()
    };
    let scroll_offset = state.scroll_offset;

    let total_history = cold_lines + hot_lines;
    let start_global = total_history.saturating_sub(scroll_offset);
    let mut lines = Vec::with_capacity(rows);

    for row_idx in 0..rows {
        let global_idx = start_global + row_idx;
        if global_idx < cold_lines {
            let stored = state
                .cold
                .get_line(global_idx)
                .cloned()
                .unwrap_or(StoredLine {
                    text: String::new(),
                    runs: Vec::new(),
                    wrapped: false,
                });
            lines.push(stored);
        } else {
            let grid_line = Line(global_idx as i32 - total_history as i32);
            let colors = state.term.colors();
            let row = &state.term.grid()[grid_line];
            lines.push(row_to_stored_line(row, colors));
        }
    }

    let cursor = if scroll_offset == 0 && mode.contains(TermMode::SHOW_CURSOR) {
        let mut point = state.term.grid().cursor.point;
        if point.line.0 >= 0 && (point.line.0 as usize) < rows {
            if state.term.grid()[point]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
            {
                point.column.0 = point.column.0.saturating_sub(1);
            }
            Some(SnapshotCursor {
                col: point.column.0.min(cols.saturating_sub(1)),
                row: point.line.0 as usize,
                shape: state.term.cursor_style().shape,
            })
        } else {
            None
        }
    } else {
        None
    };

    let selection_ranges = compute_selection_ranges(&state.term, cols, rows, scroll_offset);

    TerminalSnapshot {
        lines,
        cols,
        rows,
        cursor,
        selection_ranges,
        mode,
        cold_lines,
        hot_lines,
        scroll_offset,
        title,
        exited,
    }
}

/// Hot history and screen rows, oldest first, without trailing blank rows.
fn hot_lines(term: &Term<TabEventProxy>) -> Vec<StoredLine> {
    let grid = term.grid();
    let history = grid.history_size() as i32;
    let rows = term.screen_lines() as i32;
    let mut lines: Vec<StoredLine> = (-history..rows)
        .map(|line| row_to_stored_line(&grid[Line(line)], term.colors()))
        .collect();
    while lines.last().is_some_and(|line| line.text.is_empty()) {
        lines.pop();
    }
    lines
}

/// Unique across runs (spawn time) and within one (tab id), so a new pane never overwrites the
/// file a saved session still names.
fn new_scrollback_file_name(id: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{nanos:x}-{id}.lz4")
}

fn build_clean_shell_env(
    parent_env: impl Iterator<Item = (String, String)>,
    shell_program: &str,
    term_env: &str,
) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = parent_env
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "HOME"
                    | "USER"
                    | "LOGNAME"
                    | "TMPDIR"
                    | "LANG"
                    | "SSH_AUTH_SOCK"
                    | "XPC_FLAGS"
                    | "XPC_SERVICE_NAME"
                    | "__CF_USER_TEXT_ENCODING"
                    | "DISPLAY"
            ) || k.starts_with("LC_")
        })
        .collect();

    let overrides = [
        ("PATH", CLEAN_DEFAULT_PATH),
        ("SHELL", shell_program),
        ("TERM", term_env),
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "bliq"),
        ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
        ("TERM_SESSION_ID", ""),
    ];
    for (key, val) in overrides {
        if let Some((_, existing)) = kept.iter_mut().find(|(k, _)| k == key) {
            existing.clear();
            existing.push_str(val);
        } else {
            kept.push((key.to_owned(), val.to_owned()));
        }
    }
    kept
}

fn should_pass_login_flag(program: &str) -> bool {
    let name = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    matches!(
        name,
        "zsh" | "bash" | "sh" | "fish" | "ksh" | "dash" | "mksh" | "ash" | "tcsh" | "csh"
    )
}

fn clamp_scroll_offset(state: &mut SharedTerminal) {
    if state.term.mode().contains(TermMode::ALT_SCREEN) {
        state.scroll_offset = 0;
    } else {
        let max_scroll = state.cold.total_lines() + state.term.grid().history_size();
        state.scroll_offset = state.scroll_offset.min(max_scroll);
    }
    if state.scroll_offset == 0 {
        state.last_scroll_up_at = None;
    }
}

fn update_scroll_offset_on_output(
    scroll_offset: usize,
    added_hist: usize,
    total_hist: usize,
    alt_screen: bool,
    elapsed_since_scroll_up: Option<Duration>,
) -> usize {
    if alt_screen || scroll_offset == 0 {
        return 0;
    }
    if scroll_offset < NEAR_BOTTOM_SNAP_LINES
        && elapsed_since_scroll_up.is_none_or(|d| d >= NEAR_BOTTOM_SNAP_GRACE)
    {
        return 0;
    }
    scroll_offset.saturating_add(added_hist).min(total_hist)
}

fn clamp_viewport_point(state: &SharedTerminal, col: usize, row: usize) -> Point {
    let clamped_row = row.min(state.term.screen_lines().saturating_sub(1));
    let clamped_col = col.min(state.term.columns().saturating_sub(1));
    let safe_offset = state.scroll_offset.min(state.term.grid().history_size());
    viewport_to_point(safe_offset, Point::new(clamped_row, Column(clamped_col)))
}

fn compute_selection_ranges(
    term: &Term<TabEventProxy>,
    cols: usize,
    rows: usize,
    scroll_offset: usize,
) -> Vec<Option<(usize, usize)>> {
    let mut ranges = vec![None; rows];
    let Some(sel) = term.selection.as_ref().and_then(|s| s.to_range(term)) else {
        return ranges;
    };
    let last_col = cols.saturating_sub(1);

    for (row_idx, slot) in ranges.iter_mut().enumerate() {
        let line = viewport_to_point(scroll_offset, Point::new(row_idx, Column(0))).line;
        if line < sel.start.line || line > sel.end.line {
            continue;
        }

        let (start_col, end_col) = if sel.is_block {
            (
                sel.start.column.0.min(last_col),
                sel.end.column.0.min(last_col),
            )
        } else {
            let start = if line == sel.start.line {
                sel.start.column.0
            } else {
                0
            };
            let end = if line == sel.end.line {
                sel.end.column.0
            } else {
                last_col
            };
            (start.min(last_col), end.min(last_col))
        };

        if start_col <= end_col {
            *slot = Some((start_col, end_col));
        }
    }

    ranges
}

#[allow(clippy::too_many_arguments)]
fn run_pty_loop(
    mut pty: Pty,
    rx: Receiver<PtyCmd>,
    poller: Arc<Poller>,
    shared: Arc<FairMutex<SharedTerminal>>,
    hot_limit: usize,
    exited: Arc<AtomicBool>,
    wakeup: WakeupCallback,
    is_active_visible: Arc<AtomicBool>,
) {
    let poll_opts = PollMode::Level;
    let mut interest = PollEvent::readable(PTY_READ_WRITE_TOKEN);

    // SAFETY: `pty` lives for the entire loop and is explicitly deregistered before being dropped.
    if let Err(err) = unsafe { pty.register(&poller, interest, poll_opts) } {
        log::error!("Failed to register PTY with poller: {err}");
        exited.store(true, Ordering::Release);
        return;
    }

    let mut events = Events::new();
    let mut parser: Processor = Processor::new();
    let mut write_queue: VecDeque<(Vec<u8>, usize)> = VecDeque::new();
    let mut buf = [0u8; READ_CHUNK_SIZE];

    'event_loop: loop {
        let timeout = parser
            .sync_timeout()
            .sync_timeout()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));

        events.clear();
        if let Err(err) = poller.wait(&mut events, timeout) {
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            log::error!("PTY poller wait error: {err}");
            break 'event_loop;
        }

        let mut had_commands = false;
        loop {
            match rx.try_recv() {
                Ok(PtyCmd::Input(bytes)) => {
                    had_commands = true;
                    if !bytes.is_empty() {
                        write_queue.push_back((bytes, 0));
                    }
                }
                Ok(PtyCmd::Resize(ws)) => {
                    had_commands = true;
                    pty.on_resize(ws);
                }
                Ok(PtyCmd::Shutdown) | Err(TryRecvError::Disconnected) => break 'event_loop,
                Err(TryRecvError::Empty) => break,
            }
        }

        if events.is_empty() && !had_commands && parser.sync_timeout().sync_timeout().is_some() {
            {
                let mut state = shared.lock();
                parser.stop_sync(&mut state.term);
                state.generation = state.generation.wrapping_add(1);
                harvest_cold_scrollback(&mut state, hot_limit);
            }
            notify_repaint(&wakeup, &is_active_visible);
            continue;
        }

        if !write_queue.is_empty() && flush_pty_writes(&mut pty, &mut write_queue).is_err() {
            exited.store(true, Ordering::Release);
            notify_repaint(&wakeup, &is_active_visible);
            break 'event_loop;
        }

        let mut child_exited = false;
        let mut readable = false;
        let mut writable = false;

        for ev in events.iter() {
            match ev.key {
                PTY_CHILD_EVENT_TOKEN => {
                    if matches!(pty.next_child_event(), Some(ChildEvent::Exited(_))) {
                        child_exited = true;
                    }
                }
                PTY_READ_WRITE_TOKEN => {
                    if ev.readable {
                        readable = true;
                    }
                    if ev.writable {
                        writable = true;
                    }
                }
                _ => {}
            }
        }

        if readable || child_exited {
            let (did_output, hit_eof_or_err) =
                drain_pty_read(&mut pty, &mut buf, &mut parser, &shared, hot_limit);
            if did_output {
                notify_repaint(&wakeup, &is_active_visible);
            }
            if child_exited || hit_eof_or_err {
                exited.store(true, Ordering::Release);
                notify_repaint(&wakeup, &is_active_visible);
                break 'event_loop;
            }
        }

        if writable
            && !write_queue.is_empty()
            && flush_pty_writes(&mut pty, &mut write_queue).is_err()
        {
            exited.store(true, Ordering::Release);
            notify_repaint(&wakeup, &is_active_visible);
            break 'event_loop;
        }

        let needs_write = !write_queue.is_empty();
        if needs_write != interest.writable {
            interest.writable = needs_write;
            let _ = pty.reregister(&poller, interest, poll_opts);
        }
    }

    let _ = pty.deregister(&poller);
}

fn drain_pty_read(
    pty: &mut Pty,
    buf: &mut [u8; READ_CHUNK_SIZE],
    parser: &mut Processor,
    shared: &Arc<FairMutex<SharedTerminal>>,
    hot_limit: usize,
) -> (bool, bool) {
    let mut did_output = false;
    let mut total_bytes = 0;

    loop {
        match pty.reader().read(buf) {
            Ok(0) => return (did_output, false),
            Ok(n) => {
                let Some(chunk) = buf.get(..n) else {
                    break;
                };
                {
                    let mut state = shared.lock();
                    state.generation = state.generation.wrapping_add(1);
                    let prev_hist = state.term.grid().history_size();
                    parser.advance(&mut state.term, chunk);
                    let new_hist = state.term.grid().history_size();
                    let added_hist = new_hist.saturating_sub(prev_hist);

                    harvest_cold_scrollback(&mut state, hot_limit);

                    let alt_screen = state.term.mode().contains(TermMode::ALT_SCREEN);
                    let total_hist = state.cold.total_lines() + state.term.grid().history_size();
                    let elapsed = state.last_scroll_up_at.map(|t| t.elapsed());
                    state.scroll_offset = update_scroll_offset_on_output(
                        state.scroll_offset,
                        added_hist,
                        total_hist,
                        alt_screen,
                        elapsed,
                    );
                    if state.scroll_offset == 0 {
                        state.last_scroll_up_at = None;
                    }
                }
                did_output = true;
                total_bytes += n;
                if total_bytes >= MAX_READ_BATCH {
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.raw_os_error() == Some(EIO_ERRNO) => return (did_output, true),
            Err(err) => {
                log::warn!("PTY read error: {err}");
                return (did_output, true);
            }
        }
    }

    (did_output, false)
}

fn harvest_cold_scrollback(state: &mut SharedTerminal, hot_limit: usize) {
    let hist = state.term.grid().history_size();
    if hist < hot_limit.saturating_add(CHUNK_SIZE) {
        return;
    }
    let excess = hist - hot_limit;
    let to_spill = excess - (excess % CHUNK_SIZE);

    {
        let colors = state.term.colors();
        let grid = state.term.grid();
        let start = -(hist as i32);
        let end = start + (to_spill as i32);
        for line_idx in start..end {
            let stored = row_to_stored_line(&grid[Line(line_idx)], colors);
            if let Err(err) = state.cold.push_line(stored) {
                log::warn!("Failed to spill scrollback line: {err}");
                break;
            }
        }
    }

    state.term.grid_mut().update_history(hist - to_spill);
    state
        .term
        .grid_mut()
        .update_history(hot_limit.saturating_add(HARVEST_HEADROOM));
    clamp_scroll_offset(state);
}

fn flush_pty_writes(pty: &mut Pty, write_queue: &mut VecDeque<(Vec<u8>, usize)>) -> io::Result<()> {
    while let Some((buf, offset)) = write_queue.front_mut() {
        let Some(remaining) = buf.get(*offset..) else {
            write_queue.pop_front();
            continue;
        };
        if remaining.is_empty() {
            write_queue.pop_front();
            continue;
        }
        match pty.writer().write(remaining) {
            Ok(0) => break,
            Ok(n) => {
                *offset += n;
                if *offset >= buf.len() {
                    write_queue.pop_front();
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn notify_repaint(wakeup: &WakeupCallback, is_active_visible: &AtomicBool) {
    if is_active_visible.load(Ordering::Relaxed) {
        wakeup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_resolution_handles_default_spec_named_and_indexed() {
        let mut colors = Colors::default();
        let palette = ColorScheme::Iterm2.palette();
        assert_eq!(
            resolve_color(Color::Named(NamedColor::Foreground), &colors, palette),
            None
        );
        assert_eq!(
            resolve_color(Color::Named(NamedColor::Background), &colors, palette),
            None
        );

        colors[NamedColor::Foreground] = Some(Rgb {
            r: 10,
            g: 20,
            b: 30,
        });
        assert_eq!(
            resolve_color(Color::Named(NamedColor::Foreground), &colors, palette),
            Some(RgbColor {
                r: 10,
                g: 20,
                b: 30
            })
        );

        assert_eq!(
            resolve_color(Color::Spec(Rgb { r: 1, g: 2, b: 3 }), &colors, palette),
            Some(RgbColor { r: 1, g: 2, b: 3 })
        );

        // 256-color cube index 196 -> (5, 0, 0) -> (255, 0, 0)
        assert_eq!(
            resolve_color(Color::Indexed(196), &colors, palette),
            Some(RgbColor { r: 255, g: 0, b: 0 })
        );
        // Grayscale index 232 -> 8
        assert_eq!(
            resolve_color(Color::Indexed(232), &colors, palette),
            Some(RgbColor { r: 8, g: 8, b: 8 })
        );
        // Named ANSI fallback
        assert_eq!(
            resolve_color(Color::Named(NamedColor::BrightWhite), &colors, palette),
            Some(RgbColor {
                r: 255,
                g: 255,
                b: 255,
            })
        );
    }

    #[test]
    fn row_to_stored_line_coalesces_trims_and_skips_spacers() {
        let colors = Colors::default();
        let mut row = Row::<Cell>::new(8);

        row[Column(0)].c = 'A';
        row[Column(0)].flags.insert(Flags::BOLD);
        row[Column(1)].c = 'B';
        row[Column(1)].flags.insert(Flags::BOLD);
        row[Column(2)].c = '界';
        row[Column(2)].flags.insert(Flags::WIDE_CHAR);
        row[Column(3)].c = ' ';
        row[Column(3)].flags.insert(Flags::WIDE_CHAR_SPACER);
        row[Column(4)].c = 'C';
        row[Column(4)].flags.insert(Flags::INVERSE);
        // Columns 5..8 are trailing spaces

        let stored = row_to_stored_line(&row, &colors);
        assert_eq!(stored.text, "AB界C");
        assert!(!stored.wrapped);
        assert_eq!(stored.runs.len(), 3);
        assert_eq!(stored.runs.first().map(|r| r.byte_len), Some(2));
        assert_eq!(stored.runs.get(1).map(|r| r.byte_len), Some(3));
        assert_eq!(stored.runs.get(2).map(|r| r.byte_len), Some(1));
        assert_eq!(
            stored.runs.get(2).map(|r| (r.style.fg, r.style.bg)),
            Some((StoredColor::DefaultBg, StoredColor::DefaultFg))
        );
    }

    #[test]
    fn harvest_batches_by_chunk_and_stitches_cold_and_hot_history() {
        let (pty_tx, _pty_rx) = mpsc::channel();
        let poller = Arc::new(Poller::new().expect("poller"));
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller,
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };

        let hot_limit = 3;
        let term_config = alacritty_terminal::term::Config {
            scrolling_history: hot_limit + HARVEST_HEADROOM,
            ..Default::default()
        };
        let term = Term::new(term_config, &TabDimensions::new(20, 3), proxy);
        let cold = ColdScrollback::new().expect("cold");
        let mut state = SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            generation: 0,
        };

        let mut parser: Processor = Processor::new();
        // Below CHUNK_SIZE excess (10 lines), nothing is spilled yet.
        for i in 0..10 {
            let line = format!("pre-{i}\r\n");
            parser.advance(&mut state.term, line.as_bytes());
        }
        harvest_cold_scrollback(&mut state, hot_limit);
        assert_eq!(state.cold.total_lines(), 0);

        // Reset terminal state and push enough lines to spill one full CHUNK_SIZE batch; line-0 is ANSI red.
        parser.advance(&mut state.term, b"\x1bc");
        parser.advance(&mut state.term, b"\x1b[31mline-0\x1b[0m\r\n");
        let total_lines = CHUNK_SIZE + hot_limit + 2; // +2 screen rows above bottom
        for i in 1..total_lines {
            let line = format!("line-{i}\r\n");
            parser.advance(&mut state.term, line.as_bytes());
        }
        harvest_cold_scrollback(&mut state, hot_limit);

        assert_eq!(state.cold.total_lines(), CHUNK_SIZE);
        assert_eq!(state.term.grid().history_size(), hot_limit);

        let bottom = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert!(bottom.cursor.is_some());
        assert_eq!(
            bottom
                .lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                &format!("line-{}", total_lines - 2),
                &format!("line-{}", total_lines - 1),
                ""
            ]
        );

        // Scroll to top of cold history and check dynamic palette resolution on line-0.
        state.scroll_offset = CHUNK_SIZE + hot_limit;
        let top = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert!(top.cursor.is_none());
        assert_eq!(top.lines[0].text, "line-0");
        let fg_stored = top.lines[0].runs[0].style.fg;
        assert_eq!(fg_stored, StoredColor::Ansi(1));
        assert_ne!(
            fg_stored.resolve(ColorScheme::MacosTerminal.palette()),
            fg_stored.resolve(ColorScheme::YakuakeBreeze.palette())
        );

        // Scroll across cold/hot seam: offset = hot_limit + 1 -> [CHUNK_SIZE - 1 (cold), CHUNK_SIZE (hot), CHUNK_SIZE + 1 (hot)].
        state.scroll_offset = hot_limit + 1;
        let seam = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(
            seam.lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                &format!("line-{}", CHUNK_SIZE - 1),
                &format!("line-{CHUNK_SIZE}"),
                &format!("line-{}", CHUNK_SIZE + 1),
            ]
        );
    }

    #[test]
    fn osc_color_request_replies_follow_active_scheme() {
        let (pty_tx, pty_rx) = mpsc::channel();
        let poller = Arc::new(Poller::new().expect("poller"));
        let scheme = Arc::new(AtomicU8::new(ColorScheme::MacosTerminal.to_u8()));
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller,
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            color_scheme: Arc::clone(&scheme),
        };

        let mut term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(20, 4),
            proxy,
        );
        let mut parser: Processor = Processor::new();
        // OSC 11 query with ST / BEL
        parser.advance(&mut term, b"\x1b]11;?\x07");
        let Ok(PtyCmd::Input(reply_macos)) = pty_rx.try_recv() else {
            panic!("expected OSC 11 reply for MacosTerminal");
        };
        assert_eq!(reply_macos, b"\x1b]11;rgb:0000/0000/0000\x07");

        // Switch scheme to YakuakeBreeze (bg = [35, 38, 39] = 0x23, 0x26, 0x27)
        scheme.store(ColorScheme::YakuakeBreeze.to_u8(), Ordering::Relaxed);
        parser.advance(&mut term, b"\x1b]11;?\x07");
        let Ok(PtyCmd::Input(reply_breeze)) = pty_rx.try_recv() else {
            panic!("expected OSC 11 reply for YakuakeBreeze");
        };
        assert_eq!(reply_breeze, b"\x1b]11;rgb:2323/2626/2727\x07");
    }

    #[test]
    fn clean_shell_env_strips_secrets_and_preserves_locale_and_ssh_sock() {
        let parent = vec![
            ("HOME".to_owned(), "/Users/tester".to_owned()),
            ("USER".to_owned(), "tester".to_owned()),
            ("LC_CTYPE".to_owned(), "UTF-8".to_owned()),
            ("SSH_AUTH_SOCK".to_owned(), "/tmp/ssh.sock".to_owned()),
            (
                "AWS_SECRET_ACCESS_KEY".to_owned(),
                "super-secret".to_owned(),
            ),
            ("GITHUB_TOKEN".to_owned(), "ghp_secret".to_owned()),
            ("PATH".to_owned(), "/evil/path".to_owned()),
        ];

        let cleaned: HashMap<String, String> =
            build_clean_shell_env(parent.into_iter(), "/bin/zsh", "xterm-256color")
                .into_iter()
                .collect();

        assert_eq!(
            cleaned.get("HOME").map(String::as_str),
            Some("/Users/tester")
        );
        assert_eq!(cleaned.get("USER").map(String::as_str), Some("tester"));
        assert_eq!(cleaned.get("LC_CTYPE").map(String::as_str), Some("UTF-8"));
        assert_eq!(
            cleaned.get("SSH_AUTH_SOCK").map(String::as_str),
            Some("/tmp/ssh.sock")
        );
        assert_eq!(
            cleaned.get("PATH").map(String::as_str),
            Some(CLEAN_DEFAULT_PATH)
        );
        assert_eq!(cleaned.get("SHELL").map(String::as_str), Some("/bin/zsh"));
        assert_eq!(
            cleaned.get("TERM").map(String::as_str),
            Some("xterm-256color")
        );
        assert_eq!(
            cleaned.get("TERM_PROGRAM").map(String::as_str),
            Some("bliq")
        );
        assert!(!cleaned.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!cleaned.contains_key("GITHUB_TOKEN"));
    }

    #[test]
    fn selection_ranges_cover_multiline_and_block() {
        let (pty_tx, _pty_rx) = mpsc::channel();
        let poller = Arc::new(Poller::new().expect("poller"));
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller,
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let mut term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(10, 4),
            proxy,
        );
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(1), Column(2)),
            Side::Left,
        );
        sel.update(Point::new(Line(3), Column(5)), Side::Right);
        sel.include_all();
        term.selection = Some(sel);

        let ranges = compute_selection_ranges(&term, 10, 4, 0);
        assert_eq!(ranges, vec![None, Some((2, 9)), Some((0, 9)), Some((0, 5))]);

        let mut block = Selection::new(
            SelectionType::Block,
            Point::new(Line(0), Column(4)),
            Side::Left,
        );
        block.update(Point::new(Line(2), Column(1)), Side::Right);
        block.include_all();
        term.selection = Some(block);

        let block_ranges = compute_selection_ranges(&term, 10, 4, 0);
        assert_eq!(
            block_ranges,
            vec![Some((1, 4)), Some((1, 4)), Some((1, 4)), None]
        );
    }

    #[test]
    fn near_bottom_scroll_snaps_to_bottom_on_output_after_grace() {
        let long_ago = Some(NEAR_BOTTOM_SNAP_GRACE);
        let just_now = Some(Duration::from_millis(50));

        assert_eq!(update_scroll_offset_on_output(0, 3, 100, false, None), 0);
        assert_eq!(
            update_scroll_offset_on_output(10, 2, 100, true, just_now),
            0
        );

        // Within < 5 lines and past the grace window (or without timestamp), new output snaps to 0.
        assert_eq!(
            update_scroll_offset_on_output(1, 0, 100, false, long_ago),
            0
        );
        assert_eq!(
            update_scroll_offset_on_output(NEAR_BOTTOM_SNAP_LINES - 1, 2, 100, false, None),
            0
        );

        // During the grace window after an intentional scroll up, keep position so the user can keep scrolling.
        assert_eq!(
            update_scroll_offset_on_output(2, 1, 100, false, just_now),
            3
        );

        // At >= 5 lines above bottom, stay anchored to the same history lines even long after scrolling.
        assert_eq!(
            update_scroll_offset_on_output(NEAR_BOTTOM_SNAP_LINES, 3, 100, false, long_ago),
            NEAR_BOTTOM_SNAP_LINES + 3
        );
        assert_eq!(
            update_scroll_offset_on_output(98, 5, 100, false, long_ago),
            100
        );
    }
}
