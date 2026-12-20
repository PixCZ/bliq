use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::event::{Event as TermEvent, EventListener, OnResize, WindowSize};
use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite, Pty};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use polling::{Event as PollEvent, Events, PollMode, Poller};
use unicode_width::UnicodeWidthChar;

use crate::config::{ColorPalette, ColorScheme, Config};
use crate::scrollback::{
    CHUNK_SIZE, CellStyle, ColdScrollback, RgbColor, ScrollbackSnapshot, StoredColor, StoredLine,
    StyleRun, UnderlineStyle,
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
pub const BELL_CLEAR_DELAY: Duration = Duration::from_secs(15);
pub const MAX_SEARCH_MATCHES: usize = 10_000;
const DISABLE_MOUSE_MODES_SEQ: &[u8] =
    b"\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l";
const MOUSE_PROBE_TTL: Duration = Duration::from_millis(500);
const MOUSE_HIT_WINDOW: Duration = Duration::from_secs(3);
const MAX_PENDING_PROBES: usize = 8;
const MOUSE_STUCK_THRESHOLD: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseRescueChoice {
    Disable,
    KeepEnabled,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub global_line: usize,
    pub start_col: usize,
    pub end_col: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResults {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLink {
    pub uri: String,
    /// Viewport highlight spans: `(viewport_row, start_col, end_col_exclusive)`.
    pub spans: Vec<(usize, usize, usize)>,
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabProgress {
    #[default]
    None,
    Normal(u8),
    Error(u8),
    Indeterminate,
    Paused(u8),
}

impl TabProgress {
    const fn clamp_pct(pct: u8) -> u16 {
        if pct > 100 { 100 } else { pct as u16 }
    }

    const fn encode(self) -> u16 {
        match self {
            Self::None => 0,
            Self::Normal(pct) => (1 << 8) | Self::clamp_pct(pct),
            Self::Error(pct) => (2 << 8) | Self::clamp_pct(pct),
            Self::Indeterminate => 3 << 8,
            Self::Paused(pct) => (4 << 8) | Self::clamp_pct(pct),
        }
    }

    const fn decode(raw: u16) -> Self {
        let pct = (raw & 0xff) as u8;
        let pct = if pct > 100 { 100 } else { pct };
        match raw >> 8 {
            1 => Self::Normal(pct),
            2 => Self::Error(pct),
            3 => Self::Indeterminate,
            4 => Self::Paused(pct),
            _ => Self::None,
        }
    }
}

/// Mouse pointer shape requested by a TUI application via Kitty `OSC 22`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerShape {
    Default = 1,
    ContextMenu = 2,
    Help = 3,
    Pointer = 4,
    Progress = 5,
    Wait = 6,
    Cell = 7,
    Crosshair = 8,
    Text = 9,
    VerticalText = 10,
    Alias = 11,
    Copy = 12,
    Move = 13,
    NoDrop = 14,
    NotAllowed = 15,
    Grab = 16,
    Grabbing = 17,
    EResize = 18,
    NResize = 19,
    NeResize = 20,
    NwResize = 21,
    SResize = 22,
    SeResize = 23,
    SwResize = 24,
    WResize = 25,
    EwResize = 26,
    NsResize = 27,
    NeswResize = 28,
    NwseResize = 29,
    ColResize = 30,
    RowResize = 31,
    AllScroll = 32,
    ZoomIn = 33,
    ZoomOut = 34,
}

impl PointerShape {
    pub fn parse_name(name: &str) -> Option<Self> {
        match name.trim() {
            "default" | "left_ptr" | "arrow" => Some(Self::Default),
            "context-menu" => Some(Self::ContextMenu),
            "help" | "question_arrow" => Some(Self::Help),
            "pointer" | "hand" | "hand1" | "hand2" => Some(Self::Pointer),
            "progress" | "left_ptr_watch" => Some(Self::Progress),
            "wait" | "watch" => Some(Self::Wait),
            "cell" | "plus" => Some(Self::Cell),
            "crosshair" | "cross" | "tcross" => Some(Self::Crosshair),
            "text" | "xterm" | "ibeam" => Some(Self::Text),
            "vertical-text" => Some(Self::VerticalText),
            "alias" | "link" => Some(Self::Alias),
            "copy" => Some(Self::Copy),
            "move" | "fleur" => Some(Self::Move),
            "no-drop" => Some(Self::NoDrop),
            "not-allowed" | "crossed_circle" => Some(Self::NotAllowed),
            "grab" => Some(Self::Grab),
            "grabbing" => Some(Self::Grabbing),
            "e-resize" | "right_side" => Some(Self::EResize),
            "n-resize" | "top_side" => Some(Self::NResize),
            "ne-resize" | "top_right_corner" => Some(Self::NeResize),
            "nw-resize" | "top_left_corner" => Some(Self::NwResize),
            "s-resize" | "bottom_side" => Some(Self::SResize),
            "se-resize" | "bottom_right_corner" => Some(Self::SeResize),
            "sw-resize" | "bottom_left_corner" => Some(Self::SwResize),
            "w-resize" | "left_side" => Some(Self::WResize),
            "ew-resize" | "h_double_arrow" => Some(Self::EwResize),
            "ns-resize" | "v_double_arrow" => Some(Self::NsResize),
            "nesw-resize" => Some(Self::NeswResize),
            "nwse-resize" => Some(Self::NwseResize),
            "col-resize" | "sb_h_double_arrow" => Some(Self::ColResize),
            "row-resize" | "sb_v_double_arrow" => Some(Self::RowResize),
            "all-scroll" => Some(Self::AllScroll),
            "zoom-in" => Some(Self::ZoomIn),
            "zoom-out" => Some(Self::ZoomOut),
            _ => None,
        }
    }

    const fn encode(shape: Option<Self>) -> u8 {
        match shape {
            None => 0,
            Some(s) => s as u8,
        }
    }

    const fn decode(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Default),
            2 => Some(Self::ContextMenu),
            3 => Some(Self::Help),
            4 => Some(Self::Pointer),
            5 => Some(Self::Progress),
            6 => Some(Self::Wait),
            7 => Some(Self::Cell),
            8 => Some(Self::Crosshair),
            9 => Some(Self::Text),
            10 => Some(Self::VerticalText),
            11 => Some(Self::Alias),
            12 => Some(Self::Copy),
            13 => Some(Self::Move),
            14 => Some(Self::NoDrop),
            15 => Some(Self::NotAllowed),
            16 => Some(Self::Grab),
            17 => Some(Self::Grabbing),
            18 => Some(Self::EResize),
            19 => Some(Self::NResize),
            20 => Some(Self::NeResize),
            21 => Some(Self::NwResize),
            22 => Some(Self::SResize),
            23 => Some(Self::SeResize),
            24 => Some(Self::SwResize),
            25 => Some(Self::WResize),
            26 => Some(Self::EwResize),
            27 => Some(Self::NsResize),
            28 => Some(Self::NeswResize),
            29 => Some(Self::NwseResize),
            30 => Some(Self::ColResize),
            31 => Some(Self::RowResize),
            32 => Some(Self::AllScroll),
            33 => Some(Self::ZoomIn),
            34 => Some(Self::ZoomOut),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TabSummary {
    pub title: String,
    pub right_title: Option<String>,
    pub is_active: bool,
    pub has_bell: bool,
    pub progress: TabProgress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalNotification {
    pub title: String,
    pub body: String,
}

/// Callback invoked from PTY/parser threads when a terminal bell or OSC notification fires.
pub type NotifyCallback = Arc<dyn Fn(TerminalNotification) + Send + Sync>;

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
    pub password_input: bool,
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

    let underline = if cell.flags.contains(Flags::UNDERCURL) {
        UnderlineStyle::Curly
    } else if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
        UnderlineStyle::Double
    } else if cell.flags.contains(Flags::DOTTED_UNDERLINE) {
        UnderlineStyle::Dotted
    } else if cell.flags.contains(Flags::DASHED_UNDERLINE) {
        UnderlineStyle::Dashed
    } else if cell.flags.contains(Flags::UNDERLINE) {
        UnderlineStyle::Single
    } else {
        UnderlineStyle::None
    };
    let underline_color = cell
        .underline_color()
        .map_or(StoredColor::Default, |c| resolve_stored_color(c, colors));

    CellStyle {
        fg,
        bg,
        underline_color,
        bold: cell.flags.contains(Flags::BOLD),
        italic: cell.flags.contains(Flags::ITALIC),
        underline,
        dim: cell.flags.contains(Flags::DIM),
        strikeout: cell.flags.contains(Flags::STRIKEOUT),
    }
}

/// Appends an SGR reset + attribute sequence to `out` matching `style`.
fn append_sgr(out: &mut Vec<u8>, style: CellStyle) {
    let inverse = style.fg == StoredColor::DefaultBg || style.bg == StoredColor::DefaultFg;
    let (eff_fg, eff_bg) = if inverse {
        (style.bg, style.fg)
    } else {
        (style.fg, style.bg)
    };
    let dim_from_fg = matches!(eff_fg, StoredColor::DimAnsi(_));

    out.extend_from_slice(b"\x1b[0");
    if style.bold {
        out.extend_from_slice(b";1");
    }
    if style.dim || dim_from_fg {
        out.extend_from_slice(b";2");
    }
    if style.italic {
        out.extend_from_slice(b";3");
    }
    match style.underline {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => out.extend_from_slice(b";4"),
        UnderlineStyle::Double => out.extend_from_slice(b";4:2"),
        UnderlineStyle::Curly => out.extend_from_slice(b";4:3"),
        UnderlineStyle::Dotted => out.extend_from_slice(b";4:4"),
        UnderlineStyle::Dashed => out.extend_from_slice(b";4:5"),
    }
    match style.underline_color {
        StoredColor::Default | StoredColor::DefaultFg | StoredColor::DefaultBg => {}
        StoredColor::Ansi(idx) | StoredColor::DimAnsi(idx) => {
            let _ = write!(out, ";58;5;{idx}");
        }
        StoredColor::Rgb(RgbColor { r, g, b }) => {
            let _ = write!(out, ";58;2;{r};{g};{b}");
        }
    }
    if inverse {
        out.extend_from_slice(b";7");
    }
    if style.strikeout {
        out.extend_from_slice(b";9");
    }

    match eff_fg {
        StoredColor::Default | StoredColor::DefaultFg | StoredColor::DefaultBg => {}
        StoredColor::Ansi(idx) if idx < 8 => {
            let _ = write!(out, ";{}", 30 + idx);
        }
        StoredColor::Ansi(idx) if idx < 16 => {
            let _ = write!(out, ";{}", 90 + (idx - 8));
        }
        StoredColor::Ansi(_) => {}
        StoredColor::DimAnsi(idx) => {
            let _ = write!(out, ";{}", 30 + (idx & 7));
        }
        StoredColor::Rgb(RgbColor { r, g, b }) => {
            let _ = write!(out, ";38;2;{r};{g};{b}");
        }
    }

    match eff_bg {
        StoredColor::Default | StoredColor::DefaultFg | StoredColor::DefaultBg => {}
        StoredColor::Ansi(idx) if idx < 8 => {
            let _ = write!(out, ";{}", 40 + idx);
        }
        StoredColor::Ansi(idx) if idx < 16 => {
            let _ = write!(out, ";{}", 100 + (idx - 8));
        }
        StoredColor::Ansi(_) => {}
        StoredColor::DimAnsi(idx) => {
            let _ = write!(out, ";{}", 40 + (idx & 7));
        }
        StoredColor::Rgb(RgbColor { r, g, b }) => {
            let _ = write!(out, ";48;2;{r};{g};{b}");
        }
    }

    out.push(b'm');
}

/// Replays saved `StoredLine` rows into a fresh `Term` so restored tabs open on their last page.
fn replay_stored_lines<T: EventListener>(term: &mut Term<T>, lines: &[StoredLine]) {
    let mut buf = Vec::new();
    let mut current_style = CellStyle::default();

    for (idx, line) in lines.iter().enumerate() {
        let mut pos = 0usize;
        for run in &line.runs {
            let end = pos.saturating_add(run.byte_len as usize);
            let Some(seg) = line.text.get(pos..end) else {
                break;
            };
            pos = end;
            if run.style != current_style {
                append_sgr(&mut buf, run.style);
                current_style = run.style;
            }
            // Strip control characters so tampered scrollback on disk cannot inject escapes.
            if seg.chars().any(char::is_control) {
                for ch in seg.chars() {
                    if ch.is_control() {
                        buf.push(b' ');
                    } else {
                        let mut tmp = [0u8; 4];
                        buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                    }
                }
            } else {
                buf.extend_from_slice(seg.as_bytes());
            }
        }

        if current_style != CellStyle::default() {
            buf.extend_from_slice(b"\x1b[0m");
            current_style = CellStyle::default();
        }
        if !line.wrapped || line.text.is_empty() || idx + 1 == lines.len() {
            buf.extend_from_slice(b"\r\n");
        }
    }

    if current_style != CellStyle::default() {
        buf.extend_from_slice(b"\x1b[0m");
    }

    if !buf.is_empty() {
        let mut parser: Processor = Processor::new();
        parser.advance(term, &buf);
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
    has_bell: Arc<AtomicBool>,
    on_notify: NotifyCallback,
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
                crate::platform::dispatch_main(move || {
                    crate::platform::clipboard_set(&text);
                });
                #[cfg(not(target_os = "macos"))]
                let _ = text;
            }
            TermEvent::Bell => {
                if !self.is_active_visible.load(Ordering::Relaxed) {
                    self.has_bell.store(true, Ordering::Release);
                }
                (self.on_notify)(TerminalNotification {
                    title: self.title.lock().clone(),
                    body: String::new(),
                });
            }
            TermEvent::ChildExit(_) | TermEvent::Exit => {
                self.exited.store(true, Ordering::Release);
                self.notify_ui();
            }
            _ => {}
        }
    }
}

fn mouse_echo_probe(encoded: &[u8]) -> Option<(String, bool)> {
    if let Some(tail) = encoded.strip_prefix(b"\x1b[<") {
        let s = std::str::from_utf8(tail).ok()?;
        if s.len() >= 5 && (s.ends_with('M') || s.ends_with('m')) {
            return Some((s.to_owned(), true));
        }
        return None;
    }
    if let Some(tail) = encoded.strip_prefix(b"\x1b[M")
        && tail.len() == 3
        && tail.iter().all(|&b| (0x20..=0x7E).contains(&b))
        && tail.iter().filter(|&&b| b != b' ').count() >= 2
    {
        let s = std::str::from_utf8(tail).ok()?;
        return Some((s.to_owned(), false));
    }
    None
}

fn grid_cursor_window_text<T>(term: &Term<T>) -> String {
    let screen_lines = term.screen_lines();
    if screen_lines == 0 {
        return String::new();
    }
    let row_idx = term
        .grid()
        .cursor
        .point
        .line
        .0
        .clamp(0, screen_lines.saturating_sub(1) as i32) as usize;
    let start_row = row_idx.saturating_sub(1);
    let mut out = String::new();
    for r in start_row..=row_idx {
        if !out.is_empty() {
            out.push('\n');
        }
        let mut row_text = String::new();
        for cell in &term.grid()[Line(r as i32)] {
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            row_text.push(cell.c);
            if let Some(zw) = cell.zerowidth() {
                for &ch in zw {
                    row_text.push(ch);
                }
            }
        }
        out.push_str(row_text.trim_end_matches(' '));
    }
    out
}

#[derive(Debug, Clone)]
struct MouseProbe {
    needle: String,
    is_sgr: bool,
    sent_at: Instant,
    baseline: usize,
}

#[derive(Debug, Default)]
struct MouseStuckDetector {
    active: bool,
    dismissed: bool,
    alert_pending: bool,
    trigger_ready: bool,
    probes: VecDeque<MouseProbe>,
    hits: u8,
    last_hit_at: Option<Instant>,
}

impl MouseStuckDetector {
    fn is_suppressed(&self) -> bool {
        self.dismissed || self.alert_pending
    }

    fn has_pending_probes(&self) -> bool {
        !self.probes.is_empty() && !self.is_suppressed()
    }

    fn sync_mode(&mut self, mouse_mode_on: bool) {
        if !mouse_mode_on {
            self.active = false;
            self.dismissed = false;
            self.alert_pending = false;
            self.trigger_ready = false;
            self.probes.clear();
            self.hits = 0;
            self.last_hit_at = None;
        } else {
            self.active = true;
        }
    }

    fn record_hit(&mut self, count: u8, now: Instant) -> bool {
        if self.is_suppressed() {
            return false;
        }
        if self
            .last_hit_at
            .is_some_and(|t| now.saturating_duration_since(t) > MOUSE_HIT_WINDOW)
        {
            self.hits = 0;
        }
        self.hits = self.hits.saturating_add(count);
        self.last_hit_at = Some(now);
        if self.hits >= MOUSE_STUCK_THRESHOLD {
            self.alert_pending = true;
            self.trigger_ready = true;
            self.probes.clear();
            return true;
        }
        false
    }

    fn record_mouse_sent(
        &mut self,
        encoded: &[u8],
        local_shell: bool,
        cursor_window: &str,
        now: Instant,
    ) -> bool {
        self.active = true;
        if self.is_suppressed() {
            return false;
        }
        self.probes
            .retain(|p| now.saturating_duration_since(p.sent_at) <= MOUSE_PROBE_TTL);
        if local_shell && self.record_hit(1, now) {
            return true;
        }
        if let Some((needle, is_sgr)) = mouse_echo_probe(encoded) {
            let queued_same = self.probes.iter().filter(|p| p.needle == needle).count();
            let baseline = cursor_window.matches(&needle).count() + queued_same;
            if self.probes.len() >= MAX_PENDING_PROBES {
                self.probes.pop_front();
            }
            self.probes.push_back(MouseProbe {
                needle,
                is_sgr,
                sent_at: now,
                baseline,
            });
        }
        false
    }

    fn observe_output(&mut self, mouse_mode_on: bool, cursor_window: &str, now: Instant) {
        self.sync_mode(mouse_mode_on);
        if !mouse_mode_on || self.is_suppressed() || self.probes.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.probes);
        let mut remaining = VecDeque::with_capacity(pending.len());
        let mut added_hits: u8 = 0;

        while let Some(probe) = pending.pop_front() {
            if now.saturating_duration_since(probe.sent_at) > MOUSE_PROBE_TTL {
                continue;
            }
            let count = cursor_window.matches(&probe.needle).count();
            if count > probe.baseline {
                let delta = if probe.is_sgr {
                    u8::try_from(count.saturating_sub(probe.baseline)).unwrap_or(u8::MAX)
                } else {
                    1
                };
                added_hits = added_hits.saturating_add(delta);
            } else {
                remaining.push_back(probe);
            }
        }
        self.probes = remaining;
        if added_hits > 0 {
            self.record_hit(added_hits, now);
        }
    }

    fn take_trigger(&mut self) -> bool {
        std::mem::replace(&mut self.trigger_ready, false)
    }

    fn apply_response(&mut self, choice: MouseRescueChoice) {
        self.alert_pending = false;
        self.trigger_ready = false;
        self.probes.clear();
        self.hits = 0;
        self.last_hit_at = None;
        self.dismissed = matches!(choice, MouseRescueChoice::KeepEnabled);
    }
}

const MAX_SELECTION_WRAP_WALK: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectionAnchor {
    line: i32,
    col: usize,
    side: Side,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalSelection {
    ty: SelectionType,
    start: SelectionAnchor,
    end: SelectionAnchor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedSelection {
    start_line: i32,
    start_col: usize,
    end_line: i32,
    end_col: usize,
    is_block: bool,
    ty: SelectionType,
}

#[derive(Debug, Clone, Copy)]
struct SelectionBounds {
    topmost_line: i32,
    bottommost_line: i32,
    hot_lines: usize,
    total_history: usize,
    cols: usize,
    rows: usize,
}

struct SharedTerminal {
    term: Term<TabEventProxy>,
    cold: ColdScrollback,
    scroll_offset: usize,
    last_scroll_up_at: Option<Instant>,
    selection: Option<TerminalSelection>,
    /// Bumped on every output batch and scrollback clear; lets session saves skip unchanged panes.
    generation: u64,
    mouse_stuck: MouseStuckDetector,
}

pub struct TerminalTab {
    id: u64,
    shared: Arc<FairMutex<SharedTerminal>>,
    pty_tx: Sender<PtyCmd>,
    poller: Arc<Poller>,
    title: Arc<FairMutex<String>>,
    #[cfg(target_os = "macos")]
    child_pid: u32,
    #[cfg(target_os = "macos")]
    master_fd: i32,
    last_size: (u16, u16, u16, u16),
    exited: Arc<AtomicBool>,
    is_active_visible: Arc<AtomicBool>,
    has_bell: Arc<AtomicBool>,
    progress: Arc<AtomicU16>,
    pointer_shape: Arc<AtomicU8>,
    color_scheme_notify: Arc<AtomicBool>,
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
        on_notify: NotifyCallback,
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
            on_notify,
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
        on_notify: NotifyCallback,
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
            clean_env.into_iter().collect::<HashMap<_, _>>(),
        );

        let tty_opts = tty::Options {
            shell: Some(shell),
            working_directory,
            drain_on_exit: true,
            env,
            // Standard C runtime quoting, so arguments with spaces reach the shell intact.
            #[cfg(windows)]
            escape_args: true,
        };

        let window_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: cell_w,
            cell_height: cell_h,
        };
        let pty = tty::new(&tty_opts, window_size, id)?;
        #[cfg(target_os = "macos")]
        let child_pid = pty.child().id();
        #[cfg(target_os = "macos")]
        let master_fd = pty.file().as_raw_fd();

        let mut cold = ColdScrollback::new()?;
        let restored_path = restored_scrollback
            .as_deref()
            .and_then(SavedSession::scrollback_path);
        let tail_limit = usize::from(rows).saturating_sub(1);
        let mut restored_tail = Vec::new();
        if let Some(path) = &restored_path {
            match cold.load_saved_with_tail(path, tail_limit) {
                Ok(tail) => restored_tail = tail,
                Err(err) => log::warn!("Failed to restore scrollback {}: {err}", path.display()),
            }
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
        let has_bell = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU16::new(TabProgress::None.encode()));
        let pointer_shape = Arc::new(AtomicU8::new(PointerShape::encode(None)));
        let color_scheme_notify = Arc::new(AtomicBool::new(false));

        let proxy = TabEventProxy {
            title: Arc::clone(&title),
            default_title,
            pty_tx: pty_tx.clone(),
            poller: Arc::clone(&poller),
            exited: Arc::clone(&exited),
            wakeup: Arc::clone(&wakeup),
            is_active_visible: Arc::clone(&is_active_visible),
            has_bell: Arc::clone(&has_bell),
            on_notify: Arc::clone(&on_notify),
            color_scheme: Arc::clone(&color_scheme),
        };

        let hot_limit = cfg.hot_scrollback_lines;
        let term_config = alacritty_terminal::term::Config {
            scrolling_history: hot_limit.saturating_add(HARVEST_HEADROOM),
            ..Default::default()
        };
        let mut term = Term::new(
            term_config,
            &TabDimensions::new(cols as usize, rows as usize),
            proxy,
        );
        if !restored_tail.is_empty() {
            replay_stored_lines(&mut term, &restored_tail);
        }

        let shared = Arc::new(FairMutex::new(SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            selection: None,
            generation: 0,
            mouse_stuck: MouseStuckDetector::default(),
        }));

        let thread_shared = Arc::clone(&shared);
        let thread_poller = Arc::clone(&poller);
        let thread_exited = Arc::clone(&exited);
        let thread_visible = Arc::clone(&is_active_visible);
        let thread_title = Arc::clone(&title);
        let thread_bell = Arc::clone(&has_bell);
        let thread_progress = Arc::clone(&progress);
        let thread_pointer = Arc::clone(&pointer_shape);
        let thread_cs_notify = Arc::clone(&color_scheme_notify);
        let thread_scheme = Arc::clone(&color_scheme);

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
                    thread_title,
                    thread_bell,
                    thread_progress,
                    thread_pointer,
                    thread_cs_notify,
                    thread_scheme,
                    on_notify,
                );
            })?;

        Ok(Self {
            id,
            shared,
            pty_tx,
            poller,
            title,
            #[cfg(target_os = "macos")]
            child_pid,
            #[cfg(target_os = "macos")]
            master_fd,
            last_size: (cols, rows, cell_w, cell_h),
            exited,
            is_active_visible,
            has_bell,
            progress,
            pointer_shape,
            color_scheme_notify,
            scrollback_file,
            saved_generation: Arc::new(AtomicU64::new(u64::MAX)),
            _io_thread: Some(io_thread),
        })
    }

    pub fn id(&self) -> u64 {
        self.id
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
        let old_cols = state.term.columns();
        let old_hist = state.term.grid().history_size();
        let alt = state.term.mode().contains(TermMode::ALT_SCREEN);
        state
            .term
            .resize(TabDimensions::new(cols as usize, rows as usize));
        if old_cols != usize::from(cols) {
            state.selection = None;
        } else if !alt {
            let new_hist = state.term.grid().history_size();
            let delta = old_hist as i32 - new_hist as i32;
            shift_selection(&mut state.selection, delta);
        }
        clamp_scroll_offset(&mut state);
        state.generation = state.generation.wrapping_add(1);
    }

    /// `(total history lines, current scroll offset)` for scrollbar dragging.
    pub fn scroll_metrics(&self) -> (usize, usize) {
        let state = self.shared.lock();
        (
            state.cold.total_lines() + state.term.grid().history_size(),
            state.scroll_offset,
        )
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
        let anchor = viewport_anchor(&mut state, col, row, side);
        state.selection = Some(TerminalSelection {
            ty,
            start: anchor,
            end: anchor,
        });
    }

    pub fn update_selection(&mut self, col: usize, row: usize, side: Side) {
        let mut state = self.shared.lock();
        let anchor = viewport_anchor(&mut state, col, row, side);
        if let Some(selection) = state.selection.as_mut() {
            selection.end = anchor;
        }
    }

    pub fn clear_selection(&mut self) {
        let mut state = self.shared.lock();
        state.selection = None;
    }

    pub fn clear_scrollback(&mut self) {
        let mut state = self.shared.lock();
        state.cold.clear();
        state.term.grid_mut().clear_history();
        state.scroll_offset = 0;
        state.last_scroll_up_at = None;
        state.selection = None;
        state.generation = state.generation.wrapping_add(1);
        drop(state);
        // Otherwise the alt-screen shortcut in `export_saved_tab` keeps the pre-clear file, and
        // cleared (possibly secret) history comes back after a restart.
        if let Some(path) = SavedSession::scrollback_path(&self.scrollback_file) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn has_selection(&self) -> bool {
        let mut state = self.shared.lock();
        resolve_selection(&mut state).is_some()
    }

    pub fn selection_text(&self) -> Option<String> {
        let mut state = self.shared.lock();
        selection_text_shared(&mut state)
    }

    pub fn mode(&self) -> TermMode {
        *self.shared.lock().term.mode()
    }

    pub fn record_mouse_event(&self, encoded: &[u8], check_local_shell: bool) -> bool {
        if self.exited() {
            return false;
        }
        let local_shell =
            cfg!(target_os = "macos") && check_local_shell && self.foreground_process().is_none();
        let mut state = self.shared.lock();
        if !state.term.mode().intersects(TermMode::MOUSE_MODE) || state.mouse_stuck.is_suppressed()
        {
            return false;
        }
        let cursor_window = grid_cursor_window_text(&state.term);
        state
            .mouse_stuck
            .record_mouse_sent(encoded, local_shell, &cursor_window, Instant::now())
    }

    pub fn take_mouse_rescue_trigger(&self) -> bool {
        self.shared.lock().mouse_stuck.take_trigger()
    }

    pub fn apply_mouse_rescue_response(&self, choice: MouseRescueChoice) {
        let mut state = self.shared.lock();
        if choice == MouseRescueChoice::Disable {
            let mut parser: Processor = Processor::new();
            parser.advance(&mut state.term, DISABLE_MOUSE_MODES_SEQ);
            state.generation = state.generation.wrapping_add(1);
            state.mouse_stuck.sync_mode(false);
        }
        state.mouse_stuck.apply_response(choice);
    }

    pub fn title(&self) -> String {
        self.title.lock().clone()
    }

    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.shared.lock().generation
    }

    pub fn search_scrollback(&self, query: &str) -> SearchResults {
        let state = self.shared.lock();
        search_shared_terminal(&state, query)
    }

    pub fn search_scrollback_hot(
        &self,
        query: &str,
        limit: usize,
    ) -> (SearchResults, Option<ScrollbackSnapshot>) {
        let state = self.shared.lock();
        search_hot_shared(&state, query, limit)
    }

    pub fn scroll_to_global_line(&mut self, global_line: usize) {
        let mut state = self.shared.lock();
        scroll_shared_to_global_line(&mut state, global_line);
    }

    pub fn link_at(&mut self, col: usize, row: usize) -> Option<DetectedLink> {
        let mut state = self.shared.lock();
        link_at_shared(&mut state, col, row)
    }

    pub fn current_cwd(&self) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            (!self.exited())
                .then(|| crate::platform::process_cwd(self.child_pid))
                .flatten()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    pub fn foreground_process(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            (!self.exited())
                .then(|| crate::platform::foreground_process_name(self.master_fd, self.child_pid))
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

    pub fn has_bell(&self) -> bool {
        self.has_bell.load(Ordering::Acquire)
    }

    pub fn clear_bell(&self) {
        self.has_bell.store(false, Ordering::Release);
    }

    pub fn progress(&self) -> TabProgress {
        TabProgress::decode(self.progress.load(Ordering::Acquire))
    }

    pub fn pointer_shape(&self) -> Option<PointerShape> {
        PointerShape::decode(self.pointer_shape.load(Ordering::Acquire))
    }

    pub fn notify_color_scheme_if_subscribed(&self, scheme: ColorScheme) {
        if self.color_scheme_notify.load(Ordering::Acquire) {
            self.send_bytes(scheme.color_scheme_report_bytes().to_vec());
        }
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
        #[cfg(target_os = "macos")]
        let snap = TerminalSnapshot {
            password_input: !snap.exited
                && !snap.mode.contains(TermMode::ALT_SCREEN)
                && crate::platform::is_password_input_mode(self.master_fd),
            ..snap
        };
        snap
    }

    /// The pane's session entry, plus a scrollback snapshot unless its file already holds the
    /// current content.
    pub fn export_saved_tab(&mut self) -> (SavedTab, Option<PaneScrollback>) {
        let title = self.title();
        #[cfg(target_os = "macos")]
        let (cwd, ssh_command) = if !self.exited() {
            (
                crate::platform::process_cwd(self.child_pid),
                crate::platform::foreground_ssh_command(self.master_fd, self.child_pid),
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
    bell_clear_at: Option<Instant>,
}

impl TabSlot {
    fn single(left: TerminalTab) -> Self {
        Self {
            left,
            right: None,
            focused: PaneSide::Left,
            bell_clear_at: None,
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

    fn set_active_visible(&mut self, visible: bool) -> bool {
        self.left.set_active_visible(visible);
        if let Some(right) = &self.right {
            right.set_active_visible(visible);
        }
        let has_bell = self.has_bell();
        let (clear_now, armed_timer) =
            update_bell_clear_deadline(&mut self.bell_clear_at, has_bell, visible, Instant::now());
        if clear_now {
            self.clear_bell();
        }
        armed_timer
    }

    fn has_bell(&self) -> bool {
        self.left.has_bell() || self.right.as_ref().is_some_and(TerminalTab::has_bell)
    }

    fn progress(&self) -> TabProgress {
        let active = self.active_pane().progress();
        if active != TabProgress::None {
            return active;
        }
        match self.focused_side() {
            PaneSide::Left => self
                .right
                .as_ref()
                .map_or(TabProgress::None, TerminalTab::progress),
            PaneSide::Right => self.left.progress(),
        }
    }

    fn clear_bell(&mut self) {
        self.left.clear_bell();
        if let Some(right) = &self.right {
            right.clear_bell();
        }
        self.bell_clear_at = None;
    }

    fn expire_bell(&mut self, now: Instant) -> bool {
        if self.bell_clear_at.is_some_and(|deadline| now >= deadline) {
            self.clear_bell();
            true
        } else {
            false
        }
    }

    fn foreground_process(&self) -> Option<String> {
        self.left.foreground_process().or_else(|| {
            self.right
                .as_ref()
                .and_then(TerminalTab::foreground_process)
        })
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
    bell_timer_needed: bool,
    color_scheme: Arc<AtomicU8>,
    on_notify: NotifyCallback,
}

impl Default for TabManager {
    fn default() -> Self {
        Self::new(ColorScheme::default(), Arc::new(|_| {}))
    }
}

impl TabManager {
    pub fn new(scheme: ColorScheme, on_notify: NotifyCallback) -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            window_visible: true,
            bell_timer_needed: false,
            color_scheme: Arc::new(AtomicU8::new(scheme.to_u8())),
            on_notify,
        }
    }

    pub fn set_color_scheme(&self, scheme: ColorScheme) {
        let prev = ColorScheme::from_u8(self.color_scheme.swap(scheme.to_u8(), Ordering::Relaxed));
        if prev.is_dark() != scheme.is_dark() {
            for slot in &self.tabs {
                slot.left.notify_color_scheme_if_subscribed(scheme);
                if let Some(right) = &slot.right {
                    right.notify_color_scheme_if_subscribed(scheme);
                }
            }
        }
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
            Arc::clone(&self.on_notify),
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
            Arc::clone(&self.on_notify),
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

    pub fn take_bell_timer_needed(&mut self) -> bool {
        std::mem::replace(&mut self.bell_timer_needed, false)
    }

    pub fn expire_bells(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        for slot in &mut self.tabs {
            changed |= slot.expire_bell(now);
        }
        changed
    }

    pub fn clear_active_bell(&mut self) -> bool {
        let Some(slot) = self.tabs.get_mut(self.active) else {
            return false;
        };
        if slot.has_bell() {
            slot.clear_bell();
            true
        } else {
            false
        }
    }

    pub fn tab_foreground_process(&self, idx: usize) -> Option<String> {
        self.tabs.get(idx).and_then(TabSlot::foreground_process)
    }

    pub fn pane_by_id(&mut self, id: u64) -> Option<&mut TerminalTab> {
        for slot in &mut self.tabs {
            if slot.left.id() == id {
                return Some(&mut slot.left);
            }
            if let Some(right) = &mut slot.right
                && right.id() == id
            {
                return Some(right);
            }
        }
        None
    }

    pub fn take_active_mouse_rescue_trigger(&self) -> Option<u64> {
        let slot = self.tabs.get(self.active)?;
        let primary = slot.active_pane();
        if primary.take_mouse_rescue_trigger() {
            return Some(primary.id());
        }
        if let Some(right) = &slot.right {
            let secondary = match slot.focused_side() {
                PaneSide::Left => right,
                PaneSide::Right => &slot.left,
            };
            if secondary.take_mouse_rescue_trigger() {
                return Some(secondary.id());
            }
        }
        None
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
                has_bell: slot.has_bell(),
                progress: slot.progress(),
            })
            .collect()
    }

    pub fn has_indeterminate_progress(&self) -> bool {
        self.tabs
            .iter()
            .any(|slot| slot.progress() == TabProgress::Indeterminate)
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
            Arc::clone(&self.on_notify),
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
                            bell_clear_at: None,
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

    fn sync_active_visibility(&mut self) {
        let visible = self.window_visible;
        for (idx, slot) in self.tabs.iter_mut().enumerate() {
            if slot.set_active_visible(visible && idx == self.active) {
                self.bell_timer_needed = true;
            }
        }
    }
}

/// Updates a tab's delayed bell-clear deadline when visibility changes.
/// Returns `(clear_now, armed_timer)`.
fn update_bell_clear_deadline(
    clear_at: &mut Option<Instant>,
    has_bell: bool,
    visible: bool,
    now: Instant,
) -> (bool, bool) {
    if visible {
        if has_bell && clear_at.is_none() {
            *clear_at = Some(now + BELL_CLEAR_DELAY);
            return (false, true);
        }
        (false, false)
    } else if clear_at.is_some() {
        *clear_at = None;
        (true, false)
    } else {
        (false, false)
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

    let selection_ranges = compute_selection_ranges(state, cols, rows, scroll_offset);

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
        password_input: false,
    }
}

fn search_shared_terminal(state: &SharedTerminal, query: &str) -> SearchResults {
    let (mut results, cold_snap) = search_hot_shared(state, query, MAX_SEARCH_MATCHES);
    if cold_snap.is_some() && !results.truncated && !query.is_empty() {
        let query_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        let mut folded = Vec::new();
        state.cold.for_each_line_text_rev(|cold_idx, text| {
            if find_line_matches(
                text,
                query,
                &query_lower,
                cold_idx,
                &mut results.matches,
                MAX_SEARCH_MATCHES,
                &mut folded,
            ) {
                results.truncated = true;
                false
            } else {
                true
            }
        });
    }
    results
}

fn search_hot_shared(
    state: &SharedTerminal,
    query: &str,
    limit: usize,
) -> (SearchResults, Option<ScrollbackSnapshot>) {
    if query.is_empty() {
        return (
            SearchResults {
                matches: Vec::new(),
                truncated: false,
                generation: state.generation,
            },
            None,
        );
    }

    let query_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mode = *state.term.mode();
    let alt = mode.contains(TermMode::ALT_SCREEN);
    let rows = state.term.screen_lines();
    let grid = state.term.grid();
    let hot_lines = if alt { 0 } else { grid.history_size() };
    let cold_lines = if alt { 0 } else { state.cold.total_lines() };
    let total_history = cold_lines + hot_lines;

    let mut matches = Vec::new();
    let mut truncated = false;
    let mut buf = String::new();
    let mut folded = Vec::new();

    for r in (0..rows).rev() {
        row_plain_text(&grid[Line(r as i32)], &mut buf);
        if find_line_matches(
            &buf,
            query,
            &query_lower,
            total_history + r,
            &mut matches,
            limit,
            &mut folded,
        ) {
            truncated = true;
            break;
        }
    }

    if !alt && !truncated {
        for h in 1..=hot_lines {
            let global_line = total_history - h;
            row_plain_text(&grid[Line(-(h as i32))], &mut buf);
            if find_line_matches(
                &buf,
                query,
                &query_lower,
                global_line,
                &mut matches,
                limit,
                &mut folded,
            ) {
                truncated = true;
                break;
            }
        }
    }

    let cold_snap = if !alt && !truncated && cold_lines > 0 {
        state.cold.snapshot(Vec::new()).ok()
    } else {
        None
    };

    (
        SearchResults {
            matches,
            truncated,
            generation: state.generation,
        },
        cold_snap,
    )
}

/// Scans a `ScrollbackSnapshot` from newest to oldest, appending cold matches to `results`.
/// Returns `None` if `cancel` no longer equals `seq`.
pub fn search_cold_snapshot(
    snapshot: &ScrollbackSnapshot,
    query: &str,
    mut results: SearchResults,
    limit: usize,
    cancel: &AtomicU64,
    seq: u64,
) -> Option<SearchResults> {
    if cancel.load(Ordering::Acquire) != seq {
        return None;
    }
    if query.is_empty() || results.truncated {
        return Some(results);
    }

    let query_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut folded = Vec::new();
    let mut cancelled = false;

    snapshot.for_each_line_text_rev(|cold_idx, text| {
        if cancel.load(Ordering::Acquire) != seq {
            cancelled = true;
            return false;
        }
        if find_line_matches(
            text,
            query,
            &query_lower,
            cold_idx,
            &mut results.matches,
            limit,
            &mut folded,
        ) {
            results.truncated = true;
            false
        } else {
            true
        }
    });

    (!cancelled).then_some(results)
}

fn scroll_shared_to_global_line(state: &mut SharedTerminal, global_line: usize) {
    if state.term.mode().contains(TermMode::ALT_SCREEN) {
        return;
    }
    let rows = state.term.screen_lines();
    let total_history = state.cold.total_lines() + state.term.grid().history_size();
    let current_start = total_history.saturating_sub(state.scroll_offset);
    if global_line >= current_start && global_line < current_start + rows {
        return;
    }
    let desired_start = global_line.saturating_sub(rows / 2);
    let new_offset = total_history
        .saturating_sub(desired_start)
        .min(total_history);
    state.scroll_offset = new_offset;
    state.last_scroll_up_at = (new_offset > 0).then(Instant::now);
}

fn row_plain_text(row: &Row<Cell>, buf: &mut String) {
    buf.clear();
    for cell in row {
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        buf.push(cell.c);
        if let Some(zw) = cell.zerowidth() {
            for &ch in zw {
                buf.push(ch);
            }
        }
    }
    let trimmed_len = buf.trim_end_matches(' ').len();
    buf.truncate(trimmed_len);
}

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|win| win.eq_ignore_ascii_case(needle))
}

fn find_line_matches(
    line_text: &str,
    query: &str,
    query_lower: &[char],
    global_line: usize,
    out: &mut Vec<SearchMatch>,
    limit: usize,
    folded: &mut Vec<(char, usize, usize)>,
) -> bool {
    if line_text.is_empty() || query.is_empty() {
        return false;
    }

    if query.is_ascii() {
        let q = query.as_bytes();
        let h = line_text.as_bytes();
        if !contains_ascii_ignore_case(h, q) {
            return false;
        }
        if line_text.is_ascii() {
            let mut on_line = Vec::new();
            let mut i = 0usize;
            while i + q.len() <= h.len() {
                if let Some(slice) = h.get(i..i + q.len())
                    && slice.eq_ignore_ascii_case(q)
                {
                    on_line.push(SearchMatch {
                        global_line,
                        start_col: i,
                        end_col: i + q.len(),
                    });
                    i += q.len();
                } else {
                    i += 1;
                }
            }
            for m in on_line.into_iter().rev() {
                if out.len() >= limit {
                    return true;
                }
                out.push(m);
            }
            return false;
        }
    }

    let q_len = query_lower.len();
    if q_len == 0 {
        return false;
    }
    folded.clear();
    let mut col = 0usize;
    for ch in line_text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        let start_col = col;
        let end_col = col + w;
        for lc in ch.to_lowercase() {
            folded.push((lc, start_col, end_col));
        }
        col = end_col;
    }
    if q_len > folded.len() {
        return false;
    }

    let mut on_line = Vec::new();
    let mut i = 0usize;
    while i + q_len <= folded.len() {
        let matched = folded
            .get(i..i + q_len)
            .is_some_and(|win| win.iter().zip(query_lower).all(|((a, _, _), b)| a == b));
        if matched {
            if let (Some(first), Some(last)) = (folded.get(i), folded.get(i + q_len - 1)) {
                on_line.push(SearchMatch {
                    global_line,
                    start_col: first.1,
                    end_col: last.2,
                });
            }
            i += q_len;
        } else {
            i += 1;
        }
    }

    for m in on_line.into_iter().rev() {
        if out.len() >= limit {
            return true;
        }
        out.push(m);
    }
    false
}

/// Returns `true` for safe, launchable `http://`, `https://`, or `mailto:` URIs.
pub fn is_allowed_url(uri: &str) -> bool {
    if uri.is_empty() || uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(rest) =
        strip_ascii_prefix(uri, "https://").or_else(|| strip_ascii_prefix(uri, "http://"))
    {
        return rest
            .chars()
            .next()
            .is_some_and(|c| !matches!(c, '/' | '?' | '#'));
    }
    if let Some(rest) = strip_ascii_prefix(uri, "mailto:") {
        return rest
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty());
    }
    false
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| s.get(prefix.len()..))
        .flatten()
}

/// Detects a plain-text `http://`, `https://`, or `mailto:` URL overlapping `(target_row, target_col)`.
pub fn detect_url_at_cell(
    logical_text: &str,
    char_cells: &[(usize, usize, usize)],
    target_row: usize,
    target_col: usize,
) -> Option<DetectedLink> {
    let chars: Vec<(usize, char)> = logical_text.char_indices().collect();
    if chars.len() != char_cells.len() {
        return None;
    }

    let mut idx = 0usize;
    while idx < chars.len() {
        let &(byte_pos, _) = chars.get(idx)?;
        let prev_is_alnum = idx
            .checked_sub(1)
            .and_then(|p| chars.get(p))
            .is_some_and(|&(_, c)| c.is_ascii_alphanumeric());
        let scheme_chars = if prev_is_alnum {
            None
        } else if let Some(tail) = logical_text.get(byte_pos..) {
            if strip_ascii_prefix(tail, "https://").is_some() {
                Some(8usize)
            } else if strip_ascii_prefix(tail, "http://").is_some()
                || strip_ascii_prefix(tail, "mailto:").is_some()
            {
                Some(7usize)
            } else {
                None
            }
        } else {
            None
        };

        let Some(scheme_len) = scheme_chars else {
            idx += 1;
            continue;
        };

        let mut end_idx = idx + scheme_len;
        while let Some(&(_, ch)) = chars.get(end_idx) {
            if ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '"' | '\'' | '`') {
                break;
            }
            end_idx += 1;
        }

        let mut trimmed_end = end_idx;
        while trimmed_end > idx + scheme_len {
            let Some(&(_, last_ch)) = chars.get(trimmed_end - 1) else {
                break;
            };
            if matches!(last_ch, '.' | ',' | ';' | ':' | '!' | '?') {
                trimmed_end -= 1;
            } else if let Some(open_ch) = match last_ch {
                ')' => Some('('),
                ']' => Some('['),
                '}' => Some('{'),
                _ => None,
            } {
                let Some(slice) = chars.get(idx..trimmed_end) else {
                    break;
                };
                let opens = slice.iter().filter(|&&(_, c)| c == open_ch).count();
                let closes = slice.iter().filter(|&&(_, c)| c == last_ch).count();
                if closes > opens {
                    trimmed_end -= 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        let end_byte = chars
            .get(trimmed_end)
            .map_or(logical_text.len(), |&(b, _)| b);
        if let Some(candidate) = logical_text.get(byte_pos..end_byte)
            && is_allowed_url(candidate)
            && let Some(cell_slice) = char_cells.get(idx..trimmed_end)
            && cell_slice
                .iter()
                .any(|&(r, c, w)| r == target_row && target_col >= c && target_col < c + w)
        {
            return Some(DetectedLink {
                uri: candidate.to_owned(),
                spans: build_link_spans(cell_slice),
            });
        }

        idx = end_idx.max(idx + 1);
    }

    None
}

fn build_link_spans(cells: &[(usize, usize, usize)]) -> Vec<(usize, usize, usize)> {
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for &(row, col, width) in cells {
        let end_col = col.saturating_add(width.max(1));
        if let Some(last) = spans.last_mut()
            && last.0 == row
            && col <= last.2
        {
            last.2 = last.2.max(end_col);
        } else {
            spans.push((row, col, end_col));
        }
    }
    spans
}

fn link_at_shared(state: &mut SharedTerminal, col: usize, row: usize) -> Option<DetectedLink> {
    clamp_scroll_offset(state);
    let cols = state.term.columns();
    let rows = state.term.screen_lines();
    if row >= rows || col >= cols {
        return None;
    }

    let alt = state.term.mode().contains(TermMode::ALT_SCREEN);
    let hot_lines = if alt {
        0
    } else {
        state.term.grid().history_size()
    };
    let cold_lines = if alt { 0 } else { state.cold.total_lines() };
    let total_history = cold_lines + hot_lines;
    let start_global = total_history.saturating_sub(state.scroll_offset);

    if let Some(osc_link) = osc8_link_at(
        &state.term,
        cols,
        rows,
        cold_lines,
        total_history,
        start_global,
        col,
        row,
    ) {
        return Some(osc_link);
    }

    const MAX_WRAP_SPAN: usize = 16;
    let mut first_row = row;
    while first_row > 0 && row - first_row < MAX_WRAP_SPAN {
        let prev_global = start_global + first_row - 1;
        let Some((_, wrapped)) = row_text_for_link(state, prev_global, cold_lines, total_history)
        else {
            break;
        };
        if !wrapped {
            break;
        }
        first_row -= 1;
    }

    let mut last_row = row;
    while last_row + 1 < rows && last_row - row < MAX_WRAP_SPAN {
        let curr_global = start_global + last_row;
        let Some((_, wrapped)) = row_text_for_link(state, curr_global, cold_lines, total_history)
        else {
            break;
        };
        if !wrapped {
            break;
        }
        last_row += 1;
    }

    let mut logical_text = String::new();
    let mut char_cells = Vec::new();
    for r in first_row..=last_row {
        let Some((text, _)) = row_text_for_link(state, start_global + r, cold_lines, total_history)
        else {
            break;
        };
        let mut c_col = 0usize;
        for ch in text.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
            if c_col + w > cols {
                break;
            }
            logical_text.push(ch);
            char_cells.push((r, c_col, w));
            c_col += w;
        }
    }

    detect_url_at_cell(&logical_text, &char_cells, row, col)
}

#[expect(
    clippy::too_many_arguments,
    reason = "resolves OSC 8 cell links across live grid coordinates and cold boundary"
)]
fn osc8_link_at(
    term: &Term<TabEventProxy>,
    cols: usize,
    rows: usize,
    cold_lines: usize,
    total_history: usize,
    start_global: usize,
    col: usize,
    row: usize,
) -> Option<DetectedLink> {
    if start_global + row < cold_lines {
        return None;
    }
    let grid = term.grid();
    let grid_line = |r: usize| Line((start_global + r) as i32 - total_history as i32);

    let effective_col = |r: usize, c: usize| -> usize {
        let line = grid_line(r);
        if c > 0
            && grid[Point::new(line, Column(c))]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        {
            c - 1
        } else {
            c
        }
    };

    let target_col = effective_col(row, col);
    let target_link = grid[Point::new(grid_line(row), Column(target_col))].hyperlink()?;
    if !is_allowed_url(target_link.uri()) {
        return None;
    }

    let row_wrapped = |r: usize| -> bool {
        if start_global + r < cold_lines {
            return false;
        }
        grid[grid_line(r)]
            .last()
            .is_some_and(|c| c.flags.contains(Flags::WRAPLINE))
    };

    let cell_has_link = |r: usize, c: usize| -> bool {
        if start_global + r < cold_lines {
            return false;
        }
        let ec = effective_col(r, c);
        grid[Point::new(grid_line(r), Column(ec))]
            .hyperlink()
            .as_ref()
            == Some(&target_link)
    };

    let mut start_r = row;
    let mut start_c = target_col;
    loop {
        if start_c > 0 {
            let prev_c = effective_col(start_r, start_c - 1);
            if cell_has_link(start_r, prev_c) {
                start_c = prev_c;
                continue;
            }
            break;
        }
        if start_r > 0 && row_wrapped(start_r - 1) && cell_has_link(start_r - 1, cols - 1) {
            start_r -= 1;
            start_c = effective_col(start_r, cols - 1);
            continue;
        }
        break;
    }

    let mut end_r = row;
    let mut end_c = target_col;
    loop {
        let cell_w = if grid[Point::new(grid_line(end_r), Column(end_c))]
            .flags
            .contains(Flags::WIDE_CHAR)
        {
            2
        } else {
            1
        };
        let next_c = end_c + cell_w;
        if next_c < cols {
            if cell_has_link(end_r, next_c) {
                end_c = next_c;
                continue;
            }
            break;
        }
        if end_r + 1 < rows && row_wrapped(end_r) && cell_has_link(end_r + 1, 0) {
            end_r += 1;
            end_c = 0;
            continue;
        }
        break;
    }

    let mut spans = Vec::with_capacity(end_r - start_r + 1);
    for r in start_r..=end_r {
        let sc = if r == start_r { start_c } else { 0 };
        let ec = if r == end_r {
            let last_w = if grid[Point::new(grid_line(r), Column(end_c))]
                .flags
                .contains(Flags::WIDE_CHAR)
            {
                2
            } else {
                1
            };
            (end_c + last_w).min(cols)
        } else {
            cols
        };
        if ec > sc {
            spans.push((r, sc, ec));
        }
    }

    Some(DetectedLink {
        uri: target_link.uri().to_owned(),
        spans,
    })
}

fn row_text_for_link(
    state: &mut SharedTerminal,
    global_idx: usize,
    cold_lines: usize,
    total_history: usize,
) -> Option<(String, bool)> {
    if global_idx < cold_lines {
        return state
            .cold
            .get_line(global_idx)
            .map(|l| (l.text.clone(), l.wrapped));
    }
    let grid_line = Line(global_idx as i32 - total_history as i32);
    let grid_row = &state.term.grid()[grid_line];
    let wrapped = grid_row
        .last()
        .is_some_and(|c| c.flags.contains(Flags::WRAPLINE));
    let mut text = String::with_capacity(grid_row.len());
    for cell in grid_row {
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        text.push(cell.c);
        if let Some(zw) = cell.zerowidth() {
            for &ch in zw {
                text.push(ch);
            }
        }
    }
    if !wrapped {
        let trimmed = text.trim_end_matches(' ').len();
        text.truncate(trimmed);
    }
    Some((text, wrapped))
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

fn viewport_anchor(
    state: &mut SharedTerminal,
    col: usize,
    row: usize,
    side: Side,
) -> SelectionAnchor {
    clamp_scroll_offset(state);
    let clamped_row = row.min(state.term.screen_lines().saturating_sub(1));
    let clamped_col = col.min(state.term.columns().saturating_sub(1));
    SelectionAnchor {
        line: clamped_row as i32 - state.scroll_offset as i32,
        col: clamped_col,
        side,
    }
}

fn shift_selection(selection: &mut Option<TerminalSelection>, delta: i32) {
    if delta == 0 {
        return;
    }
    if let Some(sel) = selection.as_mut() {
        sel.start.line = sel.start.line.saturating_add(delta);
        sel.end.line = sel.end.line.saturating_add(delta);
    }
}

fn is_selection_empty(sel: &TerminalSelection) -> bool {
    match sel.ty {
        SelectionType::Simple => {
            let (mut start, mut end) = (sel.start, sel.end);
            if (start.line, start.col) > (end.line, end.col) {
                std::mem::swap(&mut start, &mut end);
            }
            start == end
                || (start.side == Side::Right
                    && end.side == Side::Left
                    && start.line == end.line
                    && start.col + 1 == end.col)
        }
        SelectionType::Block => {
            let (start, end) = (sel.start, sel.end);
            (start.col == end.col && start.side == end.side)
                || (start.col + 1 == end.col && start.side == Side::Right && end.side == Side::Left)
                || (end.col + 1 == start.col && start.side == Side::Left && end.side == Side::Right)
        }
        SelectionType::Semantic | SelectionType::Lines => false,
    }
}

fn selection_bounds(state: &SharedTerminal) -> Option<SelectionBounds> {
    let cols = state.term.columns();
    let rows = state.term.screen_lines();
    if cols == 0 || rows == 0 {
        return None;
    }
    let alt = state.term.mode().contains(TermMode::ALT_SCREEN);
    let hot_lines = if alt {
        0
    } else {
        state.term.grid().history_size()
    };
    let cold_lines = if alt { 0 } else { state.cold.total_lines() };
    let total_history = cold_lines + hot_lines;
    Some(SelectionBounds {
        topmost_line: -(total_history as i32),
        bottommost_line: (rows - 1) as i32,
        hot_lines,
        total_history,
        cols,
        rows,
    })
}

fn line_is_wrapped(
    term: &Term<TabEventProxy>,
    cold: &mut ColdScrollback,
    line: i32,
    bounds: SelectionBounds,
) -> bool {
    if line < -(bounds.hot_lines as i32) {
        let Some(cold_idx) = usize::try_from(line + bounds.total_history as i32).ok() else {
            return false;
        };
        return cold.get_line(cold_idx).is_some_and(|l| l.wrapped);
    }
    if line >= bounds.rows as i32 {
        return false;
    }
    term.grid()[Line(line)]
        .last()
        .is_some_and(|cell| cell.flags.contains(Flags::WRAPLINE))
}

fn line_col_chars(
    term: &Term<TabEventProxy>,
    cold: &mut ColdScrollback,
    line: i32,
    bounds: SelectionBounds,
) -> (Vec<Option<char>>, bool) {
    let cols = bounds.cols;
    if line < -(bounds.hot_lines as i32) {
        let mut cells = Vec::with_capacity(cols);
        let Some(cold_idx) = usize::try_from(line + bounds.total_history as i32).ok() else {
            cells.resize(cols, Some(' '));
            return (cells, false);
        };
        let Some(stored) = cold.get_line(cold_idx) else {
            cells.resize(cols, Some(' '));
            return (cells, false);
        };
        let wrapped = stored.wrapped;
        for ch in stored.text.chars() {
            if UnicodeWidthChar::width(ch) == Some(0) {
                continue;
            }
            let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
            if cells.len() >= cols {
                break;
            }
            cells.push(Some(ch));
            for _ in 1..w {
                if cells.len() >= cols {
                    break;
                }
                cells.push(None);
            }
        }
        if cells.len() < cols {
            cells.resize(cols, Some(' '));
        }
        return (cells, wrapped);
    }

    if line >= bounds.rows as i32 {
        return (vec![Some(' '); cols], false);
    }
    let row = &term.grid()[Line(line)];
    let wrapped = row
        .last()
        .is_some_and(|c| c.flags.contains(Flags::WRAPLINE));
    let mut cells = Vec::with_capacity(cols);
    for c_idx in 0..cols.min(row.len()) {
        let cell = &row[Column(c_idx)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            cells.push(None);
        } else {
            cells.push(Some(cell.c));
        }
    }
    if cells.len() < cols {
        cells.resize(cols, Some(' '));
    }
    (cells, wrapped)
}

fn semantic_expand_left(
    term: &Term<TabEventProxy>,
    cold: &mut ColdScrollback,
    bounds: SelectionBounds,
    mut line: i32,
    mut col: usize,
) -> (i32, usize) {
    let escape_chars = term.semantic_escape_chars();
    let last_col = bounds.cols.saturating_sub(1);
    let (mut row_chars, _) = line_col_chars(term, cold, line, bounds);
    let mut steps = 0usize;

    loop {
        while col > 0 {
            let prev_col = col - 1;
            if let Some(ch) = row_chars.get(prev_col).copied().flatten()
                && escape_chars.contains(ch)
            {
                if row_chars.get(col) == Some(&None) && col + 1 < bounds.cols {
                    col += 1;
                }
                return (line, col);
            }
            col = prev_col;
        }

        if line <= bounds.topmost_line || steps >= MAX_SELECTION_WRAP_WALK {
            return (line, 0);
        }
        let prev_line = line - 1;
        let (prev_chars, prev_wrapped) = line_col_chars(term, cold, prev_line, bounds);
        if !prev_wrapped {
            return (line, 0);
        }
        if let Some(ch) = prev_chars.get(last_col).copied().flatten()
            && escape_chars.contains(ch)
        {
            return (line, 0);
        }
        line = prev_line;
        col = last_col;
        row_chars = prev_chars;
        steps += 1;
    }
}

fn semantic_expand_right(
    term: &Term<TabEventProxy>,
    cold: &mut ColdScrollback,
    bounds: SelectionBounds,
    mut line: i32,
    mut col: usize,
) -> (i32, usize) {
    let escape_chars = term.semantic_escape_chars();
    let last_col = bounds.cols.saturating_sub(1);
    let (mut row_chars, mut row_wrapped) = line_col_chars(term, cold, line, bounds);
    let mut steps = 0usize;

    loop {
        while col < last_col {
            let next_col = col + 1;
            if let Some(ch) = row_chars.get(next_col).copied().flatten()
                && escape_chars.contains(ch)
            {
                return (line, col);
            }
            col = next_col;
        }

        if !row_wrapped || line >= bounds.bottommost_line || steps >= MAX_SELECTION_WRAP_WALK {
            return (line, last_col);
        }
        let next_line = line + 1;
        let (next_chars, next_wrapped) = line_col_chars(term, cold, next_line, bounds);
        if let Some(ch) = next_chars.first().copied().flatten()
            && escape_chars.contains(ch)
        {
            return (line, last_col);
        }
        line = next_line;
        col = 0;
        row_chars = next_chars;
        row_wrapped = next_wrapped;
        steps += 1;
    }
}

fn resolve_selection(state: &mut SharedTerminal) -> Option<ResolvedSelection> {
    let sel = state.selection?;
    if is_selection_empty(&sel) {
        return None;
    }
    let bounds = selection_bounds(state)?;
    let last_col = bounds.cols - 1;

    let mut start = sel.start;
    let mut end = sel.end;
    if (start.line, start.col) > (end.line, end.col) {
        std::mem::swap(&mut start, &mut end);
    }

    if end.line < bounds.topmost_line || start.line > bounds.bottommost_line {
        return None;
    }

    if start.line < bounds.topmost_line {
        start.line = bounds.topmost_line;
        if sel.ty != SelectionType::Block {
            start.col = 0;
            start.side = Side::Left;
        }
    }
    if end.line > bounds.bottommost_line {
        end.line = bounds.bottommost_line;
        if sel.ty != SelectionType::Block {
            end.col = last_col;
            end.side = Side::Right;
        }
    }
    start.col = start.col.min(last_col);
    end.col = end.col.min(last_col);

    match sel.ty {
        SelectionType::Simple => {
            if end.side == Side::Left && (start.line, start.col) != (end.line, end.col) {
                if end.col == 0 {
                    end.col = last_col;
                    end.line -= 1;
                } else {
                    end.col -= 1;
                }
            }
            if start.side == Side::Right && (start.line, start.col) != (end.line, end.col) {
                start.col += 1;
                if start.col >= bounds.cols {
                    start.col = 0;
                    start.line += 1;
                }
            }
            if (start.line, start.col) > (end.line, end.col)
                || end.line < bounds.topmost_line
                || start.line > bounds.bottommost_line
            {
                return None;
            }
            Some(ResolvedSelection {
                start_line: start.line,
                start_col: start.col,
                end_line: end.line,
                end_col: end.col,
                is_block: false,
                ty: sel.ty,
            })
        }
        SelectionType::Block => {
            if start.col > end.col {
                std::mem::swap(&mut start.side, &mut end.side);
                std::mem::swap(&mut start.col, &mut end.col);
            } else if start.col == end.col && start.side == Side::Right && end.side == Side::Left {
                std::mem::swap(&mut start.side, &mut end.side);
            }
            if end.side == Side::Left && (start.line, start.col) != (end.line, end.col) {
                if end.col == 0 {
                    return None;
                }
                end.col -= 1;
            }
            if start.side == Side::Right && (start.line, start.col) != (end.line, end.col) {
                start.col += 1;
            }
            if start.col > end.col || start.col > last_col {
                return None;
            }
            Some(ResolvedSelection {
                start_line: start.line,
                start_col: start.col,
                end_line: end.line,
                end_col: end.col.min(last_col),
                is_block: true,
                ty: sel.ty,
            })
        }
        SelectionType::Lines => {
            let mut start_line = start.line;
            let mut steps = 0usize;
            while start_line > bounds.topmost_line && steps < MAX_SELECTION_WRAP_WALK {
                if !line_is_wrapped(&state.term, &mut state.cold, start_line - 1, bounds) {
                    break;
                }
                start_line -= 1;
                steps += 1;
            }

            let mut end_line = end.line;
            steps = 0;
            while end_line < bounds.bottommost_line && steps < MAX_SELECTION_WRAP_WALK {
                if !line_is_wrapped(&state.term, &mut state.cold, end_line, bounds) {
                    break;
                }
                end_line += 1;
                steps += 1;
            }

            Some(ResolvedSelection {
                start_line,
                start_col: 0,
                end_line,
                end_col: last_col,
                is_block: false,
                ty: sel.ty,
            })
        }
        SelectionType::Semantic => {
            if start.line == end.line
                && start.col == end.col
                && start.line >= -(bounds.hot_lines as i32)
                && let Some(matching) = state
                    .term
                    .bracket_search(Point::new(Line(start.line), Column(start.col)))
            {
                let match_line = matching.line.0;
                let match_col = matching.column.0.min(last_col);
                let (s_line, s_col, e_line, e_col) =
                    if (match_line, match_col) < (start.line, start.col) {
                        (match_line, match_col, start.line, start.col)
                    } else {
                        (start.line, start.col, match_line, match_col)
                    };
                return Some(ResolvedSelection {
                    start_line: s_line,
                    start_col: s_col,
                    end_line: e_line,
                    end_col: e_col,
                    is_block: false,
                    ty: sel.ty,
                });
            }

            let (start_line, start_col) =
                semantic_expand_left(&state.term, &mut state.cold, bounds, start.line, start.col);
            let (end_line, end_col) =
                semantic_expand_right(&state.term, &mut state.cold, bounds, end.line, end.col);

            Some(ResolvedSelection {
                start_line,
                start_col,
                end_line,
                end_col,
                is_block: false,
                ty: sel.ty,
            })
        }
    }
}

fn compute_selection_ranges(
    state: &mut SharedTerminal,
    cols: usize,
    rows: usize,
    scroll_offset: usize,
) -> Vec<Option<(usize, usize)>> {
    let mut ranges = vec![None; rows];
    let Some(sel) = resolve_selection(state) else {
        return ranges;
    };
    let last_col = cols.saturating_sub(1);

    for (row_idx, slot) in ranges.iter_mut().enumerate() {
        let line = row_idx as i32 - scroll_offset as i32;
        if line < sel.start_line || line > sel.end_line {
            continue;
        }

        let (start_col, end_col) = if sel.is_block {
            (sel.start_col.min(last_col), sel.end_col.min(last_col))
        } else {
            let start = if line == sel.start_line {
                sel.start_col
            } else {
                0
            };
            let end = if line == sel.end_line {
                sel.end_col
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

fn slice_stored_line(
    line: &StoredLine,
    start_col: usize,
    end_col: usize,
    cols: usize,
    include_newline: bool,
) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    let mut last_included = false;

    for ch in line.text.chars() {
        if UnicodeWidthChar::width(ch) == Some(0) {
            if last_included {
                out.push(ch);
            }
            continue;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        if col > end_col || col >= cols {
            break;
        }
        last_included = col + w > start_col && col <= end_col;
        if last_included {
            out.push(ch);
        }
        col = col.saturating_add(w);
    }

    if include_newline && end_col >= cols.saturating_sub(1) && !line.wrapped {
        out.push('\n');
    }
    out
}

fn selection_text_shared(state: &mut SharedTerminal) -> Option<String> {
    let sel = resolve_selection(state)?;
    let bounds = selection_bounds(state)?;
    let last_col = bounds.cols - 1;
    let hot_start_line = -(bounds.hot_lines as i32);

    if sel.is_block {
        let mut res = String::new();
        for line in sel.start_line..=sel.end_line {
            let line_text = if line < hot_start_line {
                let Some(cold_idx) = usize::try_from(line + bounds.total_history as i32).ok()
                else {
                    continue;
                };
                state.cold.get_line(cold_idx).map_or_else(String::new, |l| {
                    slice_stored_line(l, sel.start_col, sel.end_col, bounds.cols, false)
                })
            } else {
                state.term.bounds_to_string(
                    Point::new(Line(line), Column(sel.start_col)),
                    Point::new(Line(line), Column(sel.end_col)),
                )
            };
            res.push_str(line_text.trim_end());
            if line < sel.end_line {
                res.push('\n');
            }
        }
        return Some(res);
    }

    let mut res = String::new();
    let cold_end = sel.end_line.min(hot_start_line - 1);
    if sel.start_line <= cold_end {
        for line in sel.start_line..=cold_end {
            let sc = if line == sel.start_line {
                sel.start_col
            } else {
                0
            };
            let ec = if line == sel.end_line {
                sel.end_col
            } else {
                last_col
            };
            if let Ok(cold_idx) = usize::try_from(line + bounds.total_history as i32)
                && let Some(stored) = state.cold.get_line(cold_idx)
            {
                res.push_str(&slice_stored_line(stored, sc, ec, bounds.cols, true));
            } else if ec >= last_col {
                res.push('\n');
            }
        }
    }

    let has_hot = sel.end_line >= hot_start_line;
    if has_hot {
        let hot_first = sel.start_line.max(hot_start_line);
        let hot_start_col = if hot_first == sel.start_line {
            sel.start_col
        } else {
            0
        };
        let hot_text = state.term.bounds_to_string(
            Point::new(Line(hot_first), Column(hot_start_col)),
            Point::new(Line(sel.end_line), Column(sel.end_col)),
        );
        res.push_str(&hot_text);
    }

    if sel.ty == SelectionType::Lines {
        if !res.ends_with('\n') {
            res.push('\n');
        }
    } else if !has_hot && let Some(stripped) = res.strip_suffix('\n') {
        res.truncate(stripped.len());
    }

    Some(res)
}

const MAX_OSC_BYTES: usize = 512;
const MAX_CSI_BYTES: usize = 32;
const MAX_POINTER_STACK: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VtScanState {
    Ground,
    Esc,
    Osc,
    OscEsc,
    OscOverflow,
    OscOverflowEsc,
    Csi,
    CsiOverflow,
}

#[derive(Debug, PartialEq, Eq)]
enum VtExtensionEvent<'a> {
    Notification { title: Option<String>, body: String },
    Progress(TabProgress),
    PointerShape(&'a str),
    ColorSchemeQuery,
    ColorSchemeNotify(bool),
    ColorSchemeModeQuery,
    Reset,
}

struct VtExtensionScanner {
    state: VtScanState,
    buf: Vec<u8>,
}

impl VtExtensionScanner {
    fn new() -> Self {
        Self {
            state: VtScanState::Ground,
            buf: Vec::with_capacity(128),
        }
    }

    fn advance(&mut self, chunk: &[u8], mut on_emit: impl FnMut(VtExtensionEvent<'_>)) {
        for &b in chunk {
            match self.state {
                VtScanState::Ground => {
                    if b == 0x1b {
                        self.state = VtScanState::Esc;
                    }
                }
                VtScanState::Esc => match b {
                    b']' => {
                        self.buf.clear();
                        self.state = VtScanState::Osc;
                    }
                    b'[' => {
                        self.buf.clear();
                        self.state = VtScanState::Csi;
                    }
                    b'c' => {
                        on_emit(VtExtensionEvent::Reset);
                        self.state = VtScanState::Ground;
                    }
                    0x1b => {}
                    _ => self.state = VtScanState::Ground,
                },
                VtScanState::Osc => match b {
                    0x07 => {
                        if let Some(ev) = parse_osc_extension(&self.buf) {
                            on_emit(ev);
                        }
                        self.buf.clear();
                        self.state = VtScanState::Ground;
                    }
                    0x1b => self.state = VtScanState::OscEsc,
                    _ => {
                        if self.buf.len() < MAX_OSC_BYTES {
                            self.buf.push(b);
                        } else {
                            self.buf.clear();
                            self.state = VtScanState::OscOverflow;
                        }
                    }
                },
                VtScanState::OscEsc => match b {
                    b'\\' | 0x07 => {
                        if let Some(ev) = parse_osc_extension(&self.buf) {
                            on_emit(ev);
                        }
                        self.buf.clear();
                        self.state = VtScanState::Ground;
                    }
                    b']' => {
                        self.buf.clear();
                        self.state = VtScanState::Osc;
                    }
                    b'[' => {
                        self.buf.clear();
                        self.state = VtScanState::Csi;
                    }
                    0x1b => {}
                    _ => {
                        self.buf.clear();
                        self.state = VtScanState::Ground;
                    }
                },
                VtScanState::OscOverflow => match b {
                    0x07 => self.state = VtScanState::Ground,
                    0x1b => self.state = VtScanState::OscOverflowEsc,
                    _ => {}
                },
                VtScanState::OscOverflowEsc => match b {
                    b'\\' | 0x07 => self.state = VtScanState::Ground,
                    b']' => {
                        self.buf.clear();
                        self.state = VtScanState::Osc;
                    }
                    b'[' => {
                        self.buf.clear();
                        self.state = VtScanState::Csi;
                    }
                    0x1b => {}
                    _ => self.state = VtScanState::OscOverflow,
                },
                VtScanState::Csi => match b {
                    0x40..=0x7E => {
                        if let Some(ev) = parse_csi_extension(&self.buf, b) {
                            on_emit(ev);
                        }
                        self.buf.clear();
                        self.state = VtScanState::Ground;
                    }
                    0x1b => {
                        self.buf.clear();
                        self.state = VtScanState::Esc;
                    }
                    0x20..=0x3F => {
                        if self.buf.len() < MAX_CSI_BYTES {
                            self.buf.push(b);
                        } else {
                            self.buf.clear();
                            self.state = VtScanState::CsiOverflow;
                        }
                    }
                    _ => {
                        self.buf.clear();
                        self.state = VtScanState::Ground;
                    }
                },
                VtScanState::CsiOverflow => match b {
                    0x40..=0x7E => self.state = VtScanState::Ground,
                    0x1b => self.state = VtScanState::Esc,
                    _ => {}
                },
            }
        }
    }
}

fn sanitize_osc_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

fn parse_osc_9_4_progress(rest: &str) -> Option<TabProgress> {
    let body = if rest == "4" {
        ""
    } else {
        rest.strip_prefix("4;")?
    };
    if body.is_empty() {
        return Some(TabProgress::None);
    }
    let mut parts = body.split(';');
    let state = parts.next()?.trim();
    let pct = parts.next().and_then(|p| p.trim().parse::<u8>().ok());
    match state {
        "0" => Some(TabProgress::None),
        "1" => Some(TabProgress::Normal(pct.unwrap_or(0).min(100))),
        "2" => Some(TabProgress::Error(pct.unwrap_or(100).min(100))),
        "3" => Some(TabProgress::Indeterminate),
        "4" => Some(TabProgress::Paused(pct.unwrap_or(100).min(100))),
        _ => None,
    }
}

fn parse_osc_extension(payload: &[u8]) -> Option<VtExtensionEvent<'_>> {
    let text = std::str::from_utf8(payload).ok()?;
    if let Some(rest) = text.strip_prefix("9;") {
        if rest == "4" || rest.starts_with("4;") {
            return parse_osc_9_4_progress(rest).map(VtExtensionEvent::Progress);
        }
        let body = sanitize_osc_text(rest, 200);
        return (!body.is_empty()).then_some(VtExtensionEvent::Notification { title: None, body });
    }
    if let Some(rest) = text.strip_prefix("22;") {
        return Some(VtExtensionEvent::PointerShape(rest));
    }
    if let Some(rest) = text.strip_prefix("777;notify;") {
        if let Some((raw_title, raw_body)) = rest.split_once(';') {
            let title = sanitize_osc_text(raw_title, 80);
            let body = sanitize_osc_text(raw_body, 200);
            let opt_title = (!title.is_empty()).then_some(title);
            return if !body.is_empty() {
                Some(VtExtensionEvent::Notification {
                    title: opt_title,
                    body,
                })
            } else {
                opt_title.map(|body| VtExtensionEvent::Notification { title: None, body })
            };
        }
        let body = sanitize_osc_text(rest, 200);
        return (!body.is_empty()).then_some(VtExtensionEvent::Notification { title: None, body });
    }
    None
}

fn parse_csi_extension(params: &[u8], final_byte: u8) -> Option<VtExtensionEvent<'static>> {
    match (params, final_byte) {
        (b"?996", b'n') => Some(VtExtensionEvent::ColorSchemeQuery),
        (b"?2031$", b'p') => Some(VtExtensionEvent::ColorSchemeModeQuery),
        (_, b'h' | b'l') => {
            let private = params.strip_prefix(b"?")?;
            private
                .split(|&b| b == b';')
                .any(|p| p == b"2031")
                .then_some(VtExtensionEvent::ColorSchemeNotify(final_byte == b'h'))
        }
        _ => None,
    }
}

fn parse_pointer_list(list: &str) -> Option<PointerShape> {
    list.split(',').find_map(PointerShape::parse_name)
}

struct PtyExtensionState<'a> {
    pointer_stack: &'a mut Vec<Option<PointerShape>>,
    mode_2031: &'a mut bool,
    title: &'a Arc<FairMutex<String>>,
    has_bell: &'a Arc<AtomicBool>,
    is_active_visible: &'a Arc<AtomicBool>,
    progress: &'a Arc<AtomicU16>,
    pointer_shape: &'a Arc<AtomicU8>,
    color_scheme_notify: &'a Arc<AtomicBool>,
    color_scheme: &'a Arc<AtomicU8>,
    on_notify: &'a NotifyCallback,
    write_queue: &'a mut VecDeque<(Vec<u8>, usize)>,
}

fn apply_vt_extension_event(ev: VtExtensionEvent<'_>, ext: &mut PtyExtensionState<'_>) {
    match ev {
        VtExtensionEvent::Notification { title, body } => {
            if !ext.is_active_visible.load(Ordering::Relaxed) {
                ext.has_bell.store(true, Ordering::Release);
            }
            (ext.on_notify)(TerminalNotification {
                title: title.unwrap_or_else(|| ext.title.lock().clone()),
                body,
            });
        }
        VtExtensionEvent::Progress(prog) => {
            ext.progress.store(prog.encode(), Ordering::Release);
        }
        VtExtensionEvent::PointerShape(payload) => {
            if payload.is_empty() {
                ext.pointer_stack.clear();
                ext.pointer_shape
                    .store(PointerShape::encode(None), Ordering::Release);
            } else if let Some(query) = payload.strip_prefix('?') {
                let mut reply = String::from("\x1b]22;");
                for (idx, tok) in query.split(',').enumerate() {
                    if idx > 0 {
                        reply.push(',');
                    }
                    reply.push(if PointerShape::parse_name(tok).is_some() {
                        '1'
                    } else {
                        '0'
                    });
                }
                reply.push_str("\x1b\\");
                ext.write_queue.push_back((reply.into_bytes(), 0));
            } else if let Some(push_list) = payload.strip_prefix('>') {
                let current = PointerShape::decode(ext.pointer_shape.load(Ordering::Relaxed));
                if ext.pointer_stack.len() >= MAX_POINTER_STACK {
                    ext.pointer_stack.remove(0);
                }
                ext.pointer_stack.push(current);
                let next = parse_pointer_list(push_list);
                ext.pointer_shape
                    .store(PointerShape::encode(next), Ordering::Release);
            } else if payload == "<" {
                let popped = ext.pointer_stack.pop().flatten();
                ext.pointer_shape
                    .store(PointerShape::encode(popped), Ordering::Release);
            } else if let Some(shape) = parse_pointer_list(payload) {
                ext.pointer_shape
                    .store(PointerShape::encode(Some(shape)), Ordering::Release);
            }
        }
        VtExtensionEvent::ColorSchemeQuery => {
            let scheme = ColorScheme::from_u8(ext.color_scheme.load(Ordering::Relaxed));
            ext.write_queue
                .push_back((scheme.color_scheme_report_bytes().to_vec(), 0));
        }
        VtExtensionEvent::ColorSchemeNotify(enabled) => {
            *ext.mode_2031 = enabled;
            ext.color_scheme_notify.store(enabled, Ordering::Release);
        }
        VtExtensionEvent::ColorSchemeModeQuery => {
            let status = if *ext.mode_2031 { 1 } else { 2 };
            ext.write_queue
                .push_back((format!("\x1b[?2031;{status}$y").into_bytes(), 0));
        }
        VtExtensionEvent::Reset => {
            ext.progress
                .store(TabProgress::None.encode(), Ordering::Release);
            ext.pointer_stack.clear();
            ext.pointer_shape
                .store(PointerShape::encode(None), Ordering::Release);
            *ext.mode_2031 = false;
            ext.color_scheme_notify.store(false, Ordering::Release);
        }
    }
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
    title: Arc<FairMutex<String>>,
    has_bell: Arc<AtomicBool>,
    progress: Arc<AtomicU16>,
    pointer_shape: Arc<AtomicU8>,
    color_scheme_notify: Arc<AtomicBool>,
    color_scheme: Arc<AtomicU8>,
    on_notify: NotifyCallback,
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
    let mut scanner = VtExtensionScanner::new();
    let mut pointer_stack: Vec<Option<PointerShape>> = Vec::new();
    let mut mode_2031 = false;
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

        for ev in events.iter() {
            match ev.key {
                PTY_CHILD_EVENT_TOKEN => {
                    if matches!(pty.next_child_event(), Some(ChildEvent::Exited(_))) {
                        child_exited = true;
                    }
                }
                PTY_READ_WRITE_TOKEN if ev.readable => {
                    readable = true;
                }
                _ => {}
            }
        }

        if readable || child_exited {
            let mut ext = PtyExtensionState {
                pointer_stack: &mut pointer_stack,
                mode_2031: &mut mode_2031,
                title: &title,
                has_bell: &has_bell,
                is_active_visible: &is_active_visible,
                progress: &progress,
                pointer_shape: &pointer_shape,
                color_scheme_notify: &color_scheme_notify,
                color_scheme: &color_scheme,
                on_notify: &on_notify,
                write_queue: &mut write_queue,
            };
            let (did_output, hit_eof_or_err) = drain_pty_read(
                &mut pty,
                &mut buf,
                &mut parser,
                &shared,
                hot_limit,
                &mut scanner,
                &mut ext,
            );
            if did_output {
                notify_repaint(&wakeup, &is_active_visible);
            }
            if child_exited || hit_eof_or_err {
                progress.store(TabProgress::None.encode(), Ordering::Release);
                pointer_shape.store(PointerShape::encode(None), Ordering::Release);
                exited.store(true, Ordering::Release);
                notify_repaint(&wakeup, &is_active_visible);
                break 'event_loop;
            }
        }

        if !write_queue.is_empty() && flush_pty_writes(&mut pty, &mut write_queue).is_err() {
            progress.store(TabProgress::None.encode(), Ordering::Release);
            pointer_shape.store(PointerShape::encode(None), Ordering::Release);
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
    scanner: &mut VtExtensionScanner,
    ext: &mut PtyExtensionState<'_>,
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
                    let prev_alt = state.term.mode().contains(TermMode::ALT_SCREEN);
                    parser.advance(&mut state.term, chunk);
                    let new_alt = state.term.mode().contains(TermMode::ALT_SCREEN);
                    let new_hist = state.term.grid().history_size();
                    let added_hist = new_hist.saturating_sub(prev_hist);
                    if prev_alt != new_alt || (!new_alt && new_hist < prev_hist) {
                        state.selection = None;
                    } else if !new_alt && added_hist > 0 {
                        shift_selection(&mut state.selection, -(added_hist as i32));
                    }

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
                    let mouse_mode_on = state.term.mode().intersects(TermMode::MOUSE_MODE);
                    if mouse_mode_on && state.mouse_stuck.has_pending_probes() {
                        let cursor_window = grid_cursor_window_text(&state.term);
                        state
                            .mouse_stuck
                            .observe_output(true, &cursor_window, Instant::now());
                    } else {
                        state.mouse_stuck.sync_mode(mouse_mode_on);
                    }
                }
                scanner.advance(chunk, |ev| {
                    apply_vt_extension_event(ev, ext);
                });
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
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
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
            selection: None,
            generation: 0,
            mouse_stuck: MouseStuckDetector::default(),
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
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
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

    fn make_test_shared(cols: usize, rows: usize, scrolling_history: usize) -> SharedTerminal {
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
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let term = Term::new(
            alacritty_terminal::term::Config {
                scrolling_history,
                ..Default::default()
            },
            &TabDimensions::new(cols, rows),
            proxy,
        );
        let cold = ColdScrollback::new().expect("cold");
        SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            selection: None,
            generation: 0,
            mouse_stuck: MouseStuckDetector::default(),
        }
    }

    #[test]
    fn selection_ranges_cover_multiline_and_block() {
        let mut state = make_test_shared(10, 4, 100);
        let start = viewport_anchor(&mut state, 2, 1, Side::Left);
        let end = viewport_anchor(&mut state, 5, 3, Side::Right);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Simple,
            start,
            end,
        });

        let ranges = compute_selection_ranges(&mut state, 10, 4, 0);
        assert_eq!(ranges, vec![None, Some((2, 9)), Some((0, 9)), Some((0, 5))]);

        let b_start = viewport_anchor(&mut state, 4, 0, Side::Right);
        let b_end = viewport_anchor(&mut state, 1, 2, Side::Left);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Block,
            start: b_start,
            end: b_end,
        });

        let block_ranges = compute_selection_ranges(&mut state, 10, 4, 0);
        assert_eq!(
            block_ranges,
            vec![Some((1, 4)), Some((1, 4)), Some((1, 4)), None]
        );
    }

    #[test]
    fn scrolled_cold_selection_with_zero_hot_lines_highlights_and_copies_cold_text() {
        let mut state = make_test_shared(20, 4, 100);
        for i in 0..10 {
            state
                .cold
                .push_line(StoredLine {
                    text: format!("cold-{i}"),
                    runs: Vec::new(),
                    wrapped: false,
                })
                .expect("push cold");
        }
        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut state.term,
            b"screen-0\r\nscreen-1\r\nscreen-2\r\nscreen-3",
        );
        assert_eq!(state.term.grid().history_size(), 0);

        state.scroll_offset = 6;
        let start = viewport_anchor(&mut state, 0, 1, Side::Left);
        let end = viewport_anchor(&mut state, 5, 1, Side::Right);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Simple,
            start,
            end,
        });

        let snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(snap.lines.get(1).map(|l| l.text.as_str()), Some("cold-5"));
        assert_eq!(snap.selection_ranges, vec![None, Some((0, 5)), None, None]);
        assert_eq!(selection_text_shared(&mut state).as_deref(), Some("cold-5"));
    }

    #[test]
    fn selection_spanning_cold_hot_seam_stitches_nonwrapped_and_wrapped_lines() {
        let mut state = make_test_shared(10, 3, 100);
        state
            .cold
            .push_line(StoredLine {
                text: "cold-top".to_owned(),
                runs: Vec::new(),
                wrapped: false,
            })
            .expect("push cold");
        state
            .cold
            .push_line(StoredLine {
                text: "0123456789".to_owned(),
                runs: Vec::new(),
                wrapped: true,
            })
            .expect("push wrapped cold");

        let mut parser: Processor = Processor::new();
        // Line 0 in hot history ("hot-cont"), screen rows below it.
        parser.advance(&mut state.term, b"hot-cont\r\nscr-0\r\nscr-1\r\nscr-2");
        assert_eq!(state.term.grid().history_size(), 1);

        // Scroll up to show [cold-top, 0123456789, hot-cont].
        state.scroll_offset = 3;
        let start = viewport_anchor(&mut state, 5, 0, Side::Left);
        let end = viewport_anchor(&mut state, 7, 2, Side::Right);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Simple,
            start,
            end,
        });

        let snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(
            snap.selection_ranges,
            vec![Some((5, 9)), Some((0, 9)), Some((0, 7))]
        );
        assert_eq!(
            selection_text_shared(&mut state).as_deref(),
            Some("top\n0123456789hot-cont")
        );
    }

    #[test]
    fn semantic_lines_and_block_selection_work_in_cold_scrollback() {
        let mut state = make_test_shared(10, 4, 100);
        for (text, wrapped) in [
            ("hi foo-bar", false),
            ("wrap-one  ", true),
            ("wrap-two", false),
            ("ab12cd", false),
            ("xy34zw", false),
        ] {
            state
                .cold
                .push_line(StoredLine {
                    text: text.to_owned(),
                    runs: Vec::new(),
                    wrapped,
                })
                .expect("push cold");
        }
        state.scroll_offset = 5;

        // Semantic double-click on "foo-bar" on row 0 (cold line 0).
        let sem = viewport_anchor(&mut state, 4, 0, Side::Left);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Semantic,
            start: sem,
            end: sem,
        });
        let sem_snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(
            sem_snap.selection_ranges,
            vec![Some((3, 9)), None, None, None]
        );
        assert_eq!(
            selection_text_shared(&mut state).as_deref(),
            Some("foo-bar")
        );

        // Triple-click Lines on wrapped cold line (row 1) expands to row 2.
        let line_anchor = viewport_anchor(&mut state, 2, 1, Side::Left);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Lines,
            start: line_anchor,
            end: line_anchor,
        });
        let line_snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(
            line_snap.selection_ranges,
            vec![None, Some((0, 9)), Some((0, 9)), None]
        );
        assert_eq!(
            selection_text_shared(&mut state).as_deref(),
            Some("wrap-one  wrap-two\n")
        );

        // Block selection across cold lines 3..=4 (rows 3 and below).
        state.scroll_offset = 2;
        let b_start = viewport_anchor(&mut state, 2, 0, Side::Left);
        let b_end = viewport_anchor(&mut state, 3, 1, Side::Right);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Block,
            start: b_start,
            end: b_end,
        });
        let block_snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(
            block_snap.selection_ranges,
            vec![Some((2, 3)), Some((2, 3)), None, None]
        );
        assert_eq!(selection_text_shared(&mut state).as_deref(), Some("12\n34"));
    }

    #[test]
    fn selection_stays_pinned_on_pty_output_and_cold_harvest() {
        let hot_limit = 3;
        let mut state = make_test_shared(20, 3, hot_limit + HARVEST_HEADROOM);
        let mut parser: Processor = Processor::new();

        for i in 0..20 {
            let line = format!("row-{i:03}\r\n");
            parser.advance(&mut state.term, line.as_bytes());
        }
        state.scroll_offset = 10;
        state.last_scroll_up_at = Some(Instant::now());

        let start = viewport_anchor(&mut state, 0, 1, Side::Left);
        let end = viewport_anchor(&mut state, 6, 1, Side::Right);
        state.selection = Some(TerminalSelection {
            ty: SelectionType::Simple,
            start,
            end,
        });

        let before_snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        let before_text = selection_text_shared(&mut state).expect("selected before output");
        assert_eq!(
            before_snap.lines.get(1).map(|l| l.text.as_str()),
            Some(before_text.as_str())
        );

        // Emit enough lines to force harvest_cold_scrollback while scrolled up.
        let prev_hist = state.term.grid().history_size();
        for i in 20..(20 + CHUNK_SIZE + 5) {
            let line = format!("row-{i:03}\r\n");
            parser.advance(&mut state.term, line.as_bytes());
        }
        let added_hist = state.term.grid().history_size().saturating_sub(prev_hist);
        shift_selection(&mut state.selection, -(added_hist as i32));
        harvest_cold_scrollback(&mut state, hot_limit);
        let total_hist = state.cold.total_lines() + state.term.grid().history_size();
        state.scroll_offset = update_scroll_offset_on_output(
            state.scroll_offset,
            added_hist,
            total_hist,
            false,
            Some(Duration::from_millis(10)),
        );

        assert!(state.cold.total_lines() >= CHUNK_SIZE);
        let after_snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(after_snap.selection_ranges, before_snap.selection_ranges);
        assert_eq!(selection_text_shared(&mut state), Some(before_text));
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

    #[test]
    fn find_line_matches_handles_ascii_unicode_wide_and_order() {
        let run = |line: &str, q: &str, limit: usize| {
            let ql: Vec<char> = q.chars().flat_map(char::to_lowercase).collect();
            let mut out = Vec::new();
            let mut folded = Vec::new();
            let truncated = find_line_matches(line, q, &ql, 7, &mut out, limit, &mut folded);
            (out, truncated)
        };

        // Non-overlapping ASCII case-insensitive, newest-to-oldest (right-to-left) on line.
        let (m, trunc) = run("aaaa Foo foo", "aa", 10);
        assert!(!trunc);
        assert_eq!(
            m,
            vec![
                SearchMatch {
                    global_line: 7,
                    start_col: 2,
                    end_col: 4,
                },
                SearchMatch {
                    global_line: 7,
                    start_col: 0,
                    end_col: 2,
                },
            ]
        );

        // ASCII query on a line with non-ASCII prompt prefix computes exact cell columns.
        let (m, _) = run("❯ echo hello", "ECHO", 10);
        assert_eq!(
            m,
            vec![SearchMatch {
                global_line: 7,
                start_col: 2,
                end_col: 6,
            }]
        );

        // Czech diacritics + wide CJK prefix column alignment.
        let (m, _) = run("中Žluťoučký kůň", "žluťoučký", 10);
        assert_eq!(
            m,
            vec![SearchMatch {
                global_line: 7,
                start_col: 2,
                end_col: 11,
            }]
        );

        // Truncation limit stops cleanly.
        let (m, trunc) = run("foo bar foo bar foo", "foo", 2);
        assert!(trunc);
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn search_scrollback_scans_screen_hot_and_cold_and_scrolls_to_match() {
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
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let hot_limit = 3;
        let term_config = alacritty_terminal::term::Config {
            scrolling_history: hot_limit + HARVEST_HEADROOM,
            ..Default::default()
        };
        let term = Term::new(term_config, &TabDimensions::new(40, 4), proxy);
        let cold = ColdScrollback::new().expect("cold");
        let mut state = SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            selection: None,
            generation: 9,
            mouse_stuck: MouseStuckDetector::default(),
        };
        let mut parser: Processor = Processor::new();
        let total = CHUNK_SIZE + hot_limit + 3;
        for i in 0..total {
            let line = if i == 10 || i == CHUNK_SIZE + 1 || i == total - 1 {
                format!("needle-{i}\r\n")
            } else {
                format!("line-{i}\r\n")
            };
            parser.advance(&mut state.term, line.as_bytes());
        }
        harvest_cold_scrollback(&mut state, hot_limit);
        assert_eq!(state.cold.total_lines(), CHUNK_SIZE);

        let res = search_shared_terminal(&state, "NEEDLE");
        assert!(!res.truncated);
        assert_eq!(res.generation, 9);
        assert_eq!(res.matches.len(), 3);
        // Ordered newest -> oldest: screen row, hot history, cold chunk.
        assert!(res.matches[0].global_line > res.matches[1].global_line);
        assert!(res.matches[1].global_line > res.matches[2].global_line);
        assert_eq!(res.matches[2].global_line, 10);

        // Split hot + async cold snapshot search matches sync search identically, and obeys cancel.
        let (hot_res, cold_snap) = search_hot_shared(&state, "NEEDLE", MAX_SEARCH_MATCHES);
        let cold_snap = cold_snap.expect("cold snapshot");
        assert_eq!(hot_res.matches.len(), 2);
        let cancel = AtomicU64::new(42);
        assert!(
            search_cold_snapshot(
                &cold_snap,
                "NEEDLE",
                hot_res.clone(),
                MAX_SEARCH_MATCHES,
                &cancel,
                41
            )
            .is_none()
        );
        let async_res = search_cold_snapshot(
            &cold_snap,
            "NEEDLE",
            hot_res,
            MAX_SEARCH_MATCHES,
            &cancel,
            42,
        )
        .expect("completed");
        assert_eq!(async_res.matches, res.matches);

        // A small limit truncates; raising it (the app's "search further") finds the rest.
        let (hot_cut, _) = search_hot_shared(&state, "NEEDLE", 1);
        assert!(hot_cut.truncated);
        assert_eq!(hot_cut.matches.len(), 1);

        // Scrolling to the deep cold match brings it into the snapshot viewport.
        scroll_shared_to_global_line(&mut state, res.matches[2].global_line);
        let snap = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert!(snap.lines.iter().any(|l| l.text == "needle-10"));
    }

    #[test]
    fn url_allowlist_and_plain_text_detection_handle_punctuation_and_wrapping() {
        assert!(is_allowed_url("https://example.com"));
        assert!(is_allowed_url("HTTP://EXAMPLE.COM/path?a=1#frag"));
        assert!(is_allowed_url("mailto:user@example.com"));
        assert!(!is_allowed_url("javascript:alert(1)"));
        assert!(!is_allowed_url("file:///etc/passwd"));
        assert!(!is_allowed_url("https:///no-host"));
        assert!(!is_allowed_url("mailto:invalid"));
        assert!(!is_allowed_url("https://bad host.com"));

        let build_cells = |lines: &[&str]| {
            let mut text = String::new();
            let mut cells = Vec::new();
            for (r, line) in lines.iter().enumerate() {
                let mut c = 0usize;
                for ch in line.chars() {
                    let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
                    text.push(ch);
                    cells.push((r, c, w));
                    c += w;
                }
            }
            (text, cells)
        };

        // Sentence punctuation + parenthesized URL + Wikipedia balanced parens + mailto.
        let (text, cells) = build_cells(&[
            "中 See (https://example.com/a), https://en.wikipedia.org/wiki/Rust_(lang). mailto:hi@bliq.app!",
        ]);
        // Hovering inside "(https://example.com/a)," skips leading '(' and trailing "),".
        let first = detect_url_at_cell(&text, &cells, 0, 12).expect("first url");
        assert_eq!(first.uri, "https://example.com/a");
        assert_eq!(first.spans, vec![(0, 8, 29)]);
        assert!(detect_url_at_cell(&text, &cells, 0, 7).is_none()); // '('
        assert!(detect_url_at_cell(&text, &cells, 0, 29).is_none()); // ')'

        let wiki = detect_url_at_cell(&text, &cells, 0, 60).expect("wiki url");
        assert_eq!(wiki.uri, "https://en.wikipedia.org/wiki/Rust_(lang)");

        let mail = detect_url_at_cell(&text, &cells, 0, 80).expect("mailto");
        assert_eq!(mail.uri, "mailto:hi@bliq.app");

        // URL wrapped across 2 rows produces 2 spans.
        let (wrapped_text, wrapped_cells) = build_cells(&["open https://exam", "ple.com/test now"]);
        let wrapped = detect_url_at_cell(&wrapped_text, &wrapped_cells, 1, 2).expect("wrapped");
        assert_eq!(wrapped.uri, "https://example.com/test");
        assert_eq!(wrapped.spans, vec![(0, 5, 17), (1, 0, 12)]);
    }

    #[test]
    fn osc8_hyperlink_detection_works_and_filters_unsafe_schemes() {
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
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 4),
            proxy,
        );
        let cold = ColdScrollback::new().expect("cold");
        let mut state = SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            selection: None,
            generation: 0,
            mouse_stuck: MouseStuckDetector::default(),
        };

        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut state.term,
            b"go \x1b]8;;https://example.com/docs\x07click here\x1b]8;;\x07 and \x1b]8;;file:///etc/passwd\x07bad\x1b]8;;\x07",
        );

        let safe = link_at_shared(&mut state, 6, 0).expect("OSC 8 link");
        assert_eq!(safe.uri, "https://example.com/docs");
        assert_eq!(safe.spans, vec![(0, 3, 13)]);

        // Unsafe file:// scheme must be rejected.
        assert!(link_at_shared(&mut state, 19, 0).is_none());
    }

    #[test]
    fn vt_extension_scanner_parses_osc9_osc777_progress_and_handles_overflow() {
        let mut scanner = VtExtensionScanner::new();
        let mut notifs = Vec::new();
        let mut progs = Vec::new();

        // Standard OSC 9 (BEL), OSC 9;4 progress, and OSC 9 (ST).
        scanner.advance(
            b"hello\x1b]9;Build done\x07mid\x1b]9;4;1;50\x07\x1b]9;Deploy\tready\x1b\\",
            |ev| match ev {
                VtExtensionEvent::Notification { title, body } => notifs.push((title, body)),
                VtExtensionEvent::Progress(p) => progs.push(p),
                _ => {}
            },
        );
        assert_eq!(
            notifs,
            vec![
                (None, "Build done".to_owned()),
                (None, "Deploy ready".to_owned()),
            ]
        );
        assert_eq!(progs, vec![TabProgress::Normal(50)]);
        notifs.clear();
        progs.clear();

        // OSC 777;notify;title;body split across 1-byte chunks + oversized OSC recovery.
        let mut stream = Vec::new();
        stream.extend_from_slice(b"\x1b]777;notify;Cargo;Tests\npassed\x07");
        stream.extend_from_slice(b"\x1b]9;");
        stream.extend(std::iter::repeat_n(b'x', MAX_OSC_BYTES + 64));
        stream.extend_from_slice(b"\x07\x1b]9;After overflow\x07");

        for byte in stream.chunks(1) {
            scanner.advance(byte, |ev| {
                if let VtExtensionEvent::Notification { title, body } = ev {
                    notifs.push((title, body));
                }
            });
        }
        assert_eq!(
            notifs,
            vec![
                (Some("Cargo".to_owned()), "Tests passed".to_owned()),
                (None, "After overflow".to_owned()),
            ]
        );
    }

    #[test]
    fn vt_extension_state_handles_progress_osc22_color_scheme_and_reset() {
        let mut scanner = VtExtensionScanner::new();
        let mut pointer_stack = Vec::new();
        let mut mode_2031 = false;
        let title = Arc::new(FairMutex::new("zsh".to_owned()));
        let has_bell = Arc::new(AtomicBool::new(false));
        let is_active_visible = Arc::new(AtomicBool::new(true));
        let progress = Arc::new(AtomicU16::new(TabProgress::None.encode()));
        let pointer_shape = Arc::new(AtomicU8::new(PointerShape::encode(None)));
        let color_scheme_notify = Arc::new(AtomicBool::new(false));
        let color_scheme = Arc::new(AtomicU8::new(ColorScheme::MacosTerminal.to_u8()));
        let notified = Arc::new(FairMutex::new(Vec::<TerminalNotification>::new()));
        let notified_clone = Arc::clone(&notified);
        let on_notify: NotifyCallback = Arc::new(move |n| notified_clone.lock().push(n));
        let mut write_queue = VecDeque::new();

        let feed = |bytes: &[u8],
                    scanner: &mut VtExtensionScanner,
                    pointer_stack: &mut Vec<Option<PointerShape>>,
                    mode_2031: &mut bool,
                    write_queue: &mut VecDeque<(Vec<u8>, usize)>| {
            let mut ext = PtyExtensionState {
                pointer_stack,
                mode_2031,
                title: &title,
                has_bell: &has_bell,
                is_active_visible: &is_active_visible,
                progress: &progress,
                pointer_shape: &pointer_shape,
                color_scheme_notify: &color_scheme_notify,
                color_scheme: &color_scheme,
                on_notify: &on_notify,
                write_queue,
            };
            scanner.advance(bytes, |ev| apply_vt_extension_event(ev, &mut ext));
        };

        // OSC 9;4 progress states, clamping, and defaults.
        feed(
            b"\x1b]9;4;1;140\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            TabProgress::decode(progress.load(Ordering::Acquire)),
            TabProgress::Normal(100)
        );
        feed(
            b"\x1b]9;4;2\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            TabProgress::decode(progress.load(Ordering::Acquire)),
            TabProgress::Error(100)
        );
        feed(
            b"\x1b]9;4;3\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            TabProgress::decode(progress.load(Ordering::Acquire)),
            TabProgress::Indeterminate
        );
        feed(
            b"\x1b]9;4;4;42\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            TabProgress::decode(progress.load(Ordering::Acquire)),
            TabProgress::Paused(42)
        );
        assert!(notified.lock().is_empty());

        // OSC 22 set, fallback list, push, pop, cap, and query.
        feed(
            b"\x1b]22;unknown_cursor,pointer\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            PointerShape::decode(pointer_shape.load(Ordering::Acquire)),
            Some(PointerShape::Pointer)
        );
        feed(
            b"\x1b]22;>wait\x1b\\",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            PointerShape::decode(pointer_shape.load(Ordering::Acquire)),
            Some(PointerShape::Wait)
        );
        feed(
            b"\x1b]22;<\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            PointerShape::decode(pointer_shape.load(Ordering::Acquire)),
            Some(PointerShape::Pointer)
        );
        feed(
            b"\x1b]22;?pointer,bogus,col-resize\x07",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            write_queue.pop_front().map(|(b, _)| b),
            Some(b"\x1b]22;1,0,1\x1b\\".to_vec())
        );

        // CSI ? 996 n and Mode 2031 across 1-byte chunks + DECRQM.
        let seq = b"\x1b[?996n\x1b[?1004;2031h\x1b[?2031$p";
        for chunk in seq.chunks(1) {
            feed(
                chunk,
                &mut scanner,
                &mut pointer_stack,
                &mut mode_2031,
                &mut write_queue,
            );
        }
        assert!(color_scheme_notify.load(Ordering::Acquire));
        assert_eq!(
            write_queue.pop_front().map(|(b, _)| b),
            Some(b"\x1b[?997;1n".to_vec())
        );
        assert_eq!(
            write_queue.pop_front().map(|(b, _)| b),
            Some(b"\x1b[?2031;1$y".to_vec())
        );

        // ESC c resets progress, pointer shape/stack, and mode 2031.
        feed(
            b"\x1bc\x1b[?2031$p",
            &mut scanner,
            &mut pointer_stack,
            &mut mode_2031,
            &mut write_queue,
        );
        assert_eq!(
            TabProgress::decode(progress.load(Ordering::Acquire)),
            TabProgress::None
        );
        assert_eq!(
            PointerShape::decode(pointer_shape.load(Ordering::Acquire)),
            None
        );
        assert!(!color_scheme_notify.load(Ordering::Acquire));
        assert_eq!(
            write_queue.pop_front().map(|(b, _)| b),
            Some(b"\x1b[?2031;2$y".to_vec())
        );
    }

    #[test]
    fn bell_clear_deadline_arms_on_show_and_clears_after_delay_or_hide() {
        let t0 = Instant::now();
        let mut clear_at = None;

        // Becoming visible with an active bell arms the grace timer instead of clearing immediately.
        assert_eq!(
            update_bell_clear_deadline(&mut clear_at, true, true, t0),
            (false, true)
        );
        let deadline = clear_at.expect("deadline armed");
        assert_eq!(deadline, t0 + BELL_CLEAR_DELAY);

        // Staying visible does not re-arm the timer.
        assert_eq!(
            update_bell_clear_deadline(&mut clear_at, true, true, t0 + Duration::from_secs(1)),
            (false, false)
        );
        assert_eq!(clear_at, Some(deadline));

        // Hiding or switching away after having seen the bell clears it right away.
        assert_eq!(
            update_bell_clear_deadline(&mut clear_at, true, false, t0 + Duration::from_secs(1)),
            (true, false)
        );
        assert_eq!(clear_at, None);
    }

    #[test]
    fn mouse_echo_probe_parses_sgr_and_printable_x10_only() {
        assert_eq!(
            mouse_echo_probe(b"\x1b[<0;43;16M"),
            Some(("0;43;16M".to_owned(), true))
        );
        assert_eq!(
            mouse_echo_probe(b"\x1b[<0;43;16m"),
            Some(("0;43;16m".to_owned(), true))
        );
        assert_eq!(
            mouse_echo_probe(b"\x1b[<64;43;16M"),
            Some(("64;43;16M".to_owned(), true))
        );
        assert_eq!(
            mouse_echo_probe(b"\x1b[M K0"),
            Some((" K0".to_owned(), false))
        );

        assert_eq!(mouse_echo_probe(b"\x1b[<1;2M"), None);
        assert_eq!(mouse_echo_probe(b"\x1b[<0;43;16X"), None);
        assert_eq!(mouse_echo_probe(b"\x1b[M  0"), None);
        assert_eq!(mouse_echo_probe(b"\x1b[M\x1fK0"), None);
        assert_eq!(mouse_echo_probe(b"\x1b[M K"), None);
    }

    #[test]
    fn stuck_detector_local_shell_requires_two_hits_within_window() {
        let t0 = Instant::now();
        let mut det = MouseStuckDetector::default();

        assert!(!det.record_mouse_sent(b"\x1b[<0;10;5M", true, "zsh% ", t0));
        assert!(!det.take_trigger());

        // Expired window resets the counter so an isolated accidental click does not accumulate forever.
        let t_late = t0 + MOUSE_HIT_WINDOW + Duration::from_millis(50);
        assert!(!det.record_mouse_sent(b"\x1b[<0;10;5m", true, "zsh% ", t_late));
        assert!(!det.take_trigger());

        // Second local-shell hit inside the window triggers immediately.
        let t_next = t_late + Duration::from_millis(20);
        assert!(det.record_mouse_sent(b"\x1b[<64;10;5M", true, "zsh% ", t_next));
        assert!(det.take_trigger());
        assert!(!det.take_trigger());
    }

    #[test]
    fn stuck_detector_echo_back_handles_ssh_bursts_duplicates_and_dismissal() {
        let t0 = Instant::now();
        let mut det = MouseStuckDetector::default();

        // Click press + release echoed over SSH triggers after 2 hits.
        assert!(!det.record_mouse_sent(b"\x1b[<0;43;16M", false, "ssh$ ", t0));
        det.observe_output(true, "ssh$ 0;43;16M", t0 + Duration::from_millis(30));
        assert!(!det.take_trigger());

        assert!(!det.record_mouse_sent(
            b"\x1b[<0;43;16m",
            false,
            "ssh$ 0;43;16M",
            t0 + Duration::from_millis(40)
        ));
        det.observe_output(
            true,
            "ssh$ 0;43;16M0;43;16m",
            t0 + Duration::from_millis(70),
        );
        assert!(det.take_trigger());

        // KeepEnabled suppresses further prompts until mouse mode leaves and re-enters.
        det.apply_response(MouseRescueChoice::KeepEnabled);
        assert!(!det.record_mouse_sent(b"\x1b[<64;43;16M", false, "ssh$ ", t0));
        det.observe_output(true, "ssh$ 64;43;16M64;43;16M", t0);
        assert!(!det.take_trigger());

        det.sync_mode(false);
        det.sync_mode(true);

        // SGR burst (>=2 echoed copies in one output chunk) triggers immediately.
        assert!(!det.record_mouse_sent(b"\x1b[<64;10;10M", false, "ssh$ ", t0));
        det.observe_output(
            true,
            "ssh$ 64;10;10M64;10;10M",
            t0 + Duration::from_millis(20),
        );
        assert!(det.take_trigger());

        // Cancelled clears pending state without dismissing future triggers.
        det.apply_response(MouseRescueChoice::Cancelled);

        // Legacy X10 caps at 1 hit per probe and needs 2 separate probes.
        assert!(!det.record_mouse_sent(b"\x1b[M K0", false, "ssh$ ", t0));
        det.observe_output(true, "ssh$  K0 K0", t0 + Duration::from_millis(20));
        assert!(!det.take_trigger());
        assert!(!det.record_mouse_sent(
            b"\x1b[M K1",
            false,
            "ssh$  K0 K0",
            t0 + Duration::from_millis(30)
        ));
        det.observe_output(true, "ssh$  K0 K0 K1", t0 + Duration::from_millis(50));
        assert!(det.take_trigger());
        det.apply_response(MouseRescueChoice::Cancelled);

        // Duplicate queued probes must NOT double-match a single echoed copy.
        assert!(!det.record_mouse_sent(b"\x1b[<64;20;10M", false, "ssh$ ", t0));
        assert!(!det.record_mouse_sent(
            b"\x1b[<64;20;10M",
            false,
            "ssh$ ",
            t0 + Duration::from_millis(10)
        ));
        det.observe_output(true, "ssh$ 64;20;10M", t0 + Duration::from_millis(30));
        assert!(!det.take_trigger());
        det.observe_output(
            true,
            "ssh$ 64;20;10M64;20;10M",
            t0 + Duration::from_millis(50),
        );
        assert!(det.take_trigger());
        det.apply_response(MouseRescueChoice::Cancelled);

        // Active TUI that consumes sequences without echoing never triggers after probe TTL.
        assert!(!det.record_mouse_sent(b"\x1b[<0;12;12M", false, "vim ", t0));
        assert!(!det.record_mouse_sent(b"\x1b[<0;12;12m", false, "vim ", t0));
        det.observe_output(
            true,
            "vim normal screen",
            t0 + MOUSE_PROBE_TTL + Duration::from_millis(1),
        );
        assert!(!det.has_pending_probes());
        assert!(!det.take_trigger());
    }

    #[test]
    fn term_grid_echo_triggers_detector_and_disable_seq_clears_mouse_modes() {
        let (pty_tx, _pty_rx) = mpsc::channel();
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller: Arc::new(Poller::new().expect("poller")),
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let mut term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 4),
            proxy,
        );
        let mut parser: Processor = Processor::new();

        parser.advance(&mut term, b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        assert!(term.mode().intersects(TermMode::MOUSE_MODE));
        assert!(term.mode().contains(TermMode::SGR_MOUSE));

        let mut det = MouseStuckDetector::default();
        let t0 = Instant::now();

        let cw0 = grid_cursor_window_text(&term);
        assert!(!det.record_mouse_sent(b"\x1b[<0;43;16M", false, &cw0, t0));
        parser.advance(&mut term, b"\x070\x080;43;16M");
        let cw1 = grid_cursor_window_text(&term);
        det.observe_output(
            term.mode().intersects(TermMode::MOUSE_MODE),
            &cw1,
            t0 + Duration::from_millis(20),
        );
        assert!(!det.take_trigger());

        assert!(!det.record_mouse_sent(
            b"\x1b[<0;43;16m",
            false,
            &cw1,
            t0 + Duration::from_millis(30)
        ));
        parser.advance(&mut term, b"\x070;43;16m");
        let cw2 = grid_cursor_window_text(&term);
        det.observe_output(
            term.mode().intersects(TermMode::MOUSE_MODE),
            &cw2,
            t0 + Duration::from_millis(50),
        );
        assert!(det.take_trigger());

        parser.advance(&mut term, DISABLE_MOUSE_MODES_SEQ);
        assert!(!term.mode().intersects(TermMode::MOUSE_MODE));
        assert!(!term.mode().contains(TermMode::SGR_MOUSE));
    }

    #[test]
    fn replay_stored_lines_preserves_text_styles_and_cursor_position() {
        let (pty_tx, _pty_rx) = mpsc::channel();
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller: Arc::new(Poller::new().expect("poller")),
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let mut src = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 6),
            proxy.clone(),
        );
        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut src,
            b"\x1b[1;31merr\x1b[0m \x1b[3;4;9;92mbright\x1b[0m\r\n\
              \x1b[38;2;12;34;56;48;2;200;150;100mrgb\x1b[0m\r\n\
              \x1b[7minv\x1b[0m \x1b[7;34minv_blue\x1b[0m\r\n",
        );

        let lines: Vec<StoredLine> = (0..3)
            .map(|r| row_to_stored_line(&src.grid()[Line(r)], src.colors()))
            .collect();

        let mut dst = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 6),
            proxy,
        );
        replay_stored_lines(&mut dst, &lines);

        for (r, expected) in lines.iter().enumerate() {
            let actual = row_to_stored_line(&dst.grid()[Line(r as i32)], dst.colors());
            assert_eq!(&actual, expected, "row {r}");
        }
        assert_eq!(dst.grid().cursor.point.line.0, 3);
        assert_eq!(dst.grid().cursor.point.column.0, 0);
    }

    #[test]
    fn restored_tail_stitches_seamlessly_with_cold_scrollback() {
        let dir = std::env::temp_dir().join(format!(
            "bliq-restore-stitch-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("pane.lz4");

        let total = CHUNK_SIZE + 10;
        let mut saved_lines = Vec::with_capacity(total);
        let mut cold_src = ColdScrollback::new().expect("cold");
        for i in 0..total {
            let text = format!("hist-{i}");
            let line = StoredLine {
                runs: vec![StyleRun {
                    byte_len: text.len() as u32,
                    style: CellStyle::default(),
                }],
                text,
                wrapped: false,
            };
            saved_lines.push(line.clone());
            if i < CHUNK_SIZE {
                cold_src.push_line(line).expect("push");
            }
        }
        cold_src
            .snapshot(saved_lines.get(CHUNK_SIZE..).unwrap_or(&[]).to_vec())
            .expect("snapshot")
            .write_to(&path, u64::MAX)
            .expect("write");

        let rows = 5usize;
        let tail_limit = rows - 1;
        let mut cold = ColdScrollback::new().expect("cold");
        let tail = cold
            .load_saved_with_tail(&path, tail_limit)
            .expect("load_saved_with_tail");
        assert_eq!(tail.len(), tail_limit);

        let (pty_tx, _pty_rx) = mpsc::channel();
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller: Arc::new(Poller::new().expect("poller")),
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let mut term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, rows),
            proxy,
        );
        replay_stored_lines(&mut term, &tail);

        let mut state = SharedTerminal {
            term,
            cold,
            scroll_offset: 0,
            last_scroll_up_at: None,
            selection: None,
            generation: 0,
            mouse_stuck: MouseStuckDetector::default(),
        };

        let bottom = build_snapshot(&mut state, "zsh".to_owned(), false);
        let first_tail_idx = total - tail_limit;
        for (row_idx, expected_idx) in (first_tail_idx..total).enumerate() {
            assert_eq!(
                bottom.lines.get(row_idx).map(|l| l.text.as_str()),
                Some(format!("hist-{expected_idx}").as_str())
            );
        }
        assert_eq!(
            bottom.lines.get(tail_limit).map(|l| l.text.as_str()),
            Some("")
        );
        assert_eq!(bottom.cursor.map(|c| (c.row, c.col)), Some((tail_limit, 0)));

        // Scrolling up by 1 line reveals the exact preceding line from cold with no gap/duplicate.
        state.scroll_offset = 1;
        let scrolled = build_snapshot(&mut state, "zsh".to_owned(), false);
        assert_eq!(
            scrolled.lines.first().map(|l| l.text.as_str()),
            Some(format!("hist-{}", first_tail_idx - 1).as_str())
        );
        assert_eq!(
            scrolled.lines.get(1).map(|l| l.text.as_str()),
            Some(format!("hist-{first_tail_idx}").as_str())
        );

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn replay_stored_lines_sanitizes_control_sequences() {
        let (pty_tx, _pty_rx) = mpsc::channel();
        let title = Arc::new(FairMutex::new("zsh".to_owned()));
        let proxy = TabEventProxy {
            title: Arc::clone(&title),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller: Arc::new(Poller::new().expect("poller")),
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let mut term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 4),
            proxy,
        );

        let benign = "kept";
        let payload = "a\x1b[2Jb\x1b]0;evil\x07c";
        let lines = vec![
            StoredLine {
                runs: vec![StyleRun {
                    byte_len: benign.len() as u32,
                    style: CellStyle::default(),
                }],
                text: benign.to_owned(),
                wrapped: false,
            },
            StoredLine {
                runs: vec![StyleRun {
                    byte_len: payload.len() as u32,
                    style: CellStyle::default(),
                }],
                text: payload.to_owned(),
                wrapped: false,
            },
        ];

        replay_stored_lines(&mut term, &lines);
        assert_eq!(title.lock().as_str(), "zsh");
        let row0 = row_to_stored_line(&term.grid()[Line(0)], term.colors());
        let row1 = row_to_stored_line(&term.grid()[Line(1)], term.colors());
        assert_eq!(row0.text, "kept");
        assert_eq!(row1.text, "a [2Jb ]0;evil c");
    }

    #[test]
    fn underline_styles_and_colors_survive_sgr_replay_roundtrip() {
        let (pty_tx, _pty_rx) = mpsc::channel();
        let proxy = TabEventProxy {
            title: Arc::new(FairMutex::new("zsh".to_owned())),
            default_title: "zsh".to_owned(),
            pty_tx,
            poller: Arc::new(Poller::new().expect("poller")),
            exited: Arc::new(AtomicBool::new(false)),
            wakeup: Arc::new(|| {}),
            is_active_visible: Arc::new(AtomicBool::new(false)),
            has_bell: Arc::new(AtomicBool::new(false)),
            on_notify: Arc::new(|_| {}),
            color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
        };
        let mut term = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 4),
            proxy,
        );
        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut term,
            b"\x1b[4:3;58;2;255;80;60merr\x1b[4:5;58;5;4mdsh\x1b[0m",
        );

        let stored = row_to_stored_line(&term.grid()[Line(0)], term.colors());
        assert_eq!(stored.runs[0].style.underline, UnderlineStyle::Curly);
        assert_eq!(
            stored.runs[0].style.underline_color,
            StoredColor::Rgb(RgbColor {
                r: 255,
                g: 80,
                b: 60
            })
        );
        assert_eq!(stored.runs[1].style.underline, UnderlineStyle::Dashed);
        assert_eq!(stored.runs[1].style.underline_color, StoredColor::Ansi(4));

        // Replay into a fresh terminal and verify both underline style and color persist.
        let mut term2 = Term::new(
            alacritty_terminal::term::Config::default(),
            &TabDimensions::new(40, 4),
            TabEventProxy {
                title: Arc::new(FairMutex::new("zsh".to_owned())),
                default_title: "zsh".to_owned(),
                pty_tx: mpsc::channel().0,
                poller: Arc::new(Poller::new().expect("poller")),
                exited: Arc::new(AtomicBool::new(false)),
                wakeup: Arc::new(|| {}),
                is_active_visible: Arc::new(AtomicBool::new(false)),
                has_bell: Arc::new(AtomicBool::new(false)),
                on_notify: Arc::new(|_| {}),
                color_scheme: Arc::new(AtomicU8::new(ColorScheme::default().to_u8())),
            },
        );
        replay_stored_lines(&mut term2, std::slice::from_ref(&stored));
        let replayed = row_to_stored_line(&term2.grid()[Line(0)], term2.colors());
        assert_eq!(replayed, stored);
    }
}
