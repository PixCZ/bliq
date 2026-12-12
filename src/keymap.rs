//! Pure-Rust key translation and paste formatting independent of GUI and PTY crates.

use crate::config::KeymapProfile;

/// Logical keyboard key independent of any windowing backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    F(u8),
}

/// Modifier key state (`alt` = macOS Option, `cmd` = macOS Command / Super).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub cmd: bool,
}

/// Kitty keyboard protocol progressive enhancement flags (`CSI > flags u`).
pub const KITTY_DISAMBIGUATE: u8 = 1 << 0;
pub const KITTY_REPORT_EVENTS: u8 = 1 << 1;
pub const KITTY_REPORT_ALTERNATE: u8 = 1 << 2;
pub const KITTY_REPORT_ALL_KEYS: u8 = 1 << 3;
pub const KITTY_REPORT_TEXT: u8 = 1 << 4;

/// Key event transition for Kitty keyboard protocol (`REPORT_EVENT_TYPES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyEventType {
    #[default]
    Press,
    Repeat,
    Release,
}

/// Active terminal mode flags that affect key encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TermKeyMode {
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub alt_screen: bool,
    pub kitty_flags: u8,
}

/// User-configurable keymap options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeymapOptions {
    pub cmd_c_sends_sigint_without_selection: bool,
    pub keymap_profile: KeymapProfile,
}

/// Mouse button identifier for terminal mouse reporting (X10 / SGR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    None,
}

/// Mouse event kind for terminal mouse reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEventKind {
    Press,
    Release,
    Drag,
    Move,
}

/// Encodes a mouse event as an SGR (`\x1b[<...`) or legacy X10 (`\x1b[M...`) escape sequence.
pub fn encode_mouse_event(
    button: MouseButton,
    kind: MouseEventKind,
    col: usize,
    row: usize,
    mods: Modifiers,
    sgr: bool,
) -> Vec<u8> {
    let base = match button {
        MouseButton::Left => 0u8,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
        MouseButton::None => 35,
    };
    let motion_bit = match kind {
        MouseEventKind::Drag | MouseEventKind::Move => 32u8,
        MouseEventKind::Press | MouseEventKind::Release => 0,
    };
    let mod_bits = (if mods.shift { 4u8 } else { 0 })
        | (if mods.alt { 8 } else { 0 })
        | (if mods.ctrl { 16 } else { 0 });

    if sgr {
        let cb = base | motion_bit | mod_bits;
        let suffix = match kind {
            MouseEventKind::Release => 'm',
            _ => 'M',
        };
        return format!(
            "\x1b[<{cb};{};{}{suffix}",
            col.saturating_add(1),
            row.saturating_add(1)
        )
        .into_bytes();
    }

    let legacy_base = match (button, kind) {
        (_, MouseEventKind::Release) => 3u8,
        _ => base,
    };
    let cb = 32u8.saturating_add(legacy_base | motion_bit | mod_bits);
    let x = 32u8.saturating_add(col.saturating_add(1).min(223) as u8);
    let y = 32u8.saturating_add(row.saturating_add(1).min(223) as u8);
    vec![0x1b, b'[', b'M', cb, x, y]
}

/// Encodes mouse wheel scrolling into arrow-key sequences for alternate-screen pagers (`less`, `man`).
pub fn encode_alt_scroll(lines: i32, app_cursor: bool) -> Vec<u8> {
    if lines == 0 {
        return Vec::new();
    }
    let seq: &[u8] = match (lines > 0, app_cursor) {
        (true, true) => b"\x1bOA",
        (true, false) => b"\x1b[A",
        (false, true) => b"\x1bOB",
        (false, false) => b"\x1b[B",
    };
    let count = lines.unsigned_abs() as usize;
    let mut out = Vec::with_capacity(seq.len().saturating_mul(count));
    for _ in 0..count {
        out.extend_from_slice(seq);
    }
    out
}

/// Resulting action for a translated key event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    SendBytes(Vec<u8>),
    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    SelectTab(usize),
    SplitRight,
    FocusLeftPane,
    FocusRightPane,
    ScrollPageUp,
    ScrollPageDown,
    ScrollLines(i32),
    Copy,
    Paste,
    ClearScrollback,
    OpenSearch,
    HideWindow,
    FontSizeIncrease,
    FontSizeDecrease,
    FontSizeReset,
    OpenSettings,
    None,
}

/// Translates a logical key press into a terminal byte sequence or UI action.
pub fn translate_key(
    key: Key,
    mods: Modifiers,
    mode: TermKeyMode,
    has_selection: bool,
    opts: KeymapOptions,
) -> KeyAction {
    translate_key_event(
        key,
        mods,
        mode,
        has_selection,
        opts,
        KeyEventType::Press,
        None,
    )
}

/// Translates a logical key press, repeat, or release event into a terminal byte sequence or UI action.
pub fn translate_key_event(
    key: Key,
    mods: Modifiers,
    mode: TermKeyMode,
    has_selection: bool,
    opts: KeymapOptions,
    event_type: KeyEventType,
    text: Option<&str>,
) -> KeyAction {
    let effective_mods = match opts.keymap_profile {
        KeymapProfile::LinuxSwapped => Modifiers {
            ctrl: mods.cmd,
            cmd: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
        },
        KeymapProfile::Macos | KeymapProfile::Linux => mods,
    };

    if event_type == KeyEventType::Release {
        if (mode.kitty_flags & KITTY_REPORT_EVENTS) == 0 {
            return KeyAction::None;
        }
        return translate_kitty_key(key, effective_mods, mode, event_type, text);
    }

    match opts.keymap_profile {
        KeymapProfile::Macos => {
            if let Some(action) = translate_macos_shortcut(key, mods, mode, has_selection, opts) {
                return action;
            }
            if mods.cmd {
                return translate_cmd_editing(key, mods, false);
            }
        }
        KeymapProfile::Linux => {
            if let Some(action) =
                translate_linux_mac_kb_shortcut(key, mods, mode, has_selection, opts)
            {
                return action;
            }
            if mods.cmd {
                return translate_cmd_editing(key, mods, true);
            }
        }
        KeymapProfile::LinuxSwapped => {
            if let Some(action) =
                translate_linux_swapped_shortcut(key, effective_mods, mode, has_selection)
            {
                return action;
            }
            if effective_mods.cmd {
                return KeyAction::None;
            }
        }
    }

    if mode.kitty_flags != 0 {
        translate_kitty_key(key, effective_mods, mode, event_type, text)
    } else {
        translate_terminal_key(key, effective_mods, mode)
    }
}

/// Formats pasted text for PTY input, stripping unsafe control characters and wrapping in bracketed paste.
pub fn format_paste(text: &str, bracketed_paste: bool) -> Vec<u8> {
    if !bracketed_paste {
        return text
            .replace("\r\n", "\r")
            .replace('\n', "\r")
            .chars()
            .filter(|&c| !c.is_control() || matches!(c, '\t' | '\r'))
            .collect::<String>()
            .into_bytes();
    }

    // Strip embedded paste-end sequences repeatedly so nested patterns cannot survive,
    // then strip raw ESC / ^C / C1 CSI that could abort prompts or escape bracketed mode.
    let mut sanitized = text.replace("\x1b[201~", "");
    while sanitized.contains("\x1b[201~") {
        sanitized = sanitized.replace("\x1b[201~", "");
    }
    let sanitized: String = sanitized
        .chars()
        .filter(|&c| !matches!(c, '\x1b' | '\x03' | '\u{9b}'))
        .collect();

    let mut out = Vec::with_capacity(sanitized.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

fn translate_macos_shortcut(
    key: Key,
    mods: Modifiers,
    mode: TermKeyMode,
    has_selection: bool,
    opts: KeymapOptions,
) -> Option<KeyAction> {
    if mods.cmd && !mods.ctrl && !mods.alt {
        if !mods.shift {
            return match key {
                Key::Char('t' | 'T') => Some(KeyAction::NewTab),
                Key::Char('w' | 'W') => Some(KeyAction::CloseTab),
                Key::Char(c @ '1'..='9') => {
                    Some(KeyAction::SelectTab((c as usize) - ('1' as usize)))
                }
                Key::Char('d' | 'D') => Some(KeyAction::SplitRight),
                Key::Char('[') => Some(KeyAction::FocusLeftPane),
                Key::Char(']') => Some(KeyAction::FocusRightPane),
                Key::Char('h' | 'H') => Some(KeyAction::HideWindow),
                Key::Char('c' | 'C') => {
                    if has_selection {
                        Some(KeyAction::Copy)
                    } else if opts.cmd_c_sends_sigint_without_selection {
                        Some(KeyAction::SendBytes(vec![0x03]))
                    } else {
                        Some(KeyAction::None)
                    }
                }
                Key::Char('v' | 'V') => Some(KeyAction::Paste),
                Key::Char('f' | 'F') => Some(KeyAction::OpenSearch),
                Key::Char('k' | 'K') => Some(KeyAction::ClearScrollback),
                Key::Char('=' | '+') => Some(KeyAction::FontSizeIncrease),
                Key::Char('-') => Some(KeyAction::FontSizeDecrease),
                Key::Char('0') => Some(KeyAction::FontSizeReset),
                Key::Char(',') => Some(KeyAction::OpenSettings),
                Key::Up if !mode.alt_screen => Some(KeyAction::ScrollLines(1)),
                Key::Down if !mode.alt_screen => Some(KeyAction::ScrollLines(-1)),
                Key::PageUp if !mode.alt_screen => Some(KeyAction::ScrollPageUp),
                Key::PageDown if !mode.alt_screen => Some(KeyAction::ScrollPageDown),
                _ => None,
            };
        }
        return match key {
            Key::Right | Key::Char(']' | '}') => Some(KeyAction::NextTab),
            Key::Left | Key::Char('[' | '{') => Some(KeyAction::PrevTab),
            Key::Char('e' | 'E') => Some(KeyAction::SplitRight),
            Key::Char('=' | '+') => Some(KeyAction::FontSizeIncrease),
            _ => None,
        };
    }

    if mods.cmd && mods.alt && !mods.ctrl && !mods.shift {
        return match key {
            Key::Left => Some(KeyAction::FocusLeftPane),
            Key::Right => Some(KeyAction::FocusRightPane),
            _ => None,
        };
    }

    if mods.ctrl && !mods.cmd && !mods.alt && key == Key::Tab {
        return Some(if mods.shift {
            KeyAction::PrevTab
        } else {
            KeyAction::NextTab
        });
    }

    if !mode.alt_screen && mods.shift && !mods.ctrl && !mods.alt && !mods.cmd {
        return match key {
            Key::PageUp => Some(KeyAction::ScrollPageUp),
            Key::PageDown => Some(KeyAction::ScrollPageDown),
            _ => None,
        };
    }

    None
}

fn translate_linux_mac_kb_shortcut(
    key: Key,
    mods: Modifiers,
    mode: TermKeyMode,
    has_selection: bool,
    opts: KeymapOptions,
) -> Option<KeyAction> {
    if mods.cmd && !mods.ctrl && !mods.alt {
        if !mods.shift {
            return match key {
                Key::Char('t' | 'T') => Some(KeyAction::NewTab),
                Key::Char('w' | 'W') => Some(KeyAction::CloseTab),
                Key::Char(c @ '1'..='9') => {
                    Some(KeyAction::SelectTab((c as usize) - ('1' as usize)))
                }
                Key::Char('c' | 'C') => {
                    if has_selection {
                        Some(KeyAction::Copy)
                    } else if opts.cmd_c_sends_sigint_without_selection {
                        Some(KeyAction::SendBytes(vec![0x03]))
                    } else {
                        Some(KeyAction::None)
                    }
                }
                Key::Char('v' | 'V') => Some(KeyAction::Paste),
                Key::Char('f' | 'F') => Some(KeyAction::OpenSearch),
                Key::Char('k' | 'K') => Some(KeyAction::ClearScrollback),
                Key::Char('=' | '+') => Some(KeyAction::FontSizeIncrease),
                Key::Char('-') => Some(KeyAction::FontSizeDecrease),
                Key::Char('0') => Some(KeyAction::FontSizeReset),
                Key::Char(',') => Some(KeyAction::OpenSettings),
                _ => None,
            };
        }
        return match key {
            Key::Right => Some(KeyAction::NextTab),
            Key::Left => Some(KeyAction::PrevTab),
            Key::Char('e' | 'E') => Some(KeyAction::SplitRight),
            Key::Char('t' | 'T') => Some(KeyAction::NewTab),
            Key::Char('w' | 'W') => Some(KeyAction::CloseTab),
            Key::Char('c' | 'C') => Some(KeyAction::Copy),
            Key::Char('v' | 'V') => Some(KeyAction::Paste),
            Key::Char('f' | 'F') => Some(KeyAction::OpenSearch),
            Key::Char('k' | 'K') => Some(KeyAction::ClearScrollback),
            Key::Char('=' | '+') => Some(KeyAction::FontSizeIncrease),
            _ => None,
        };
    }

    if mods.ctrl && !mods.cmd && !mods.alt {
        if mods.shift {
            return match key {
                Key::Char('e' | 'E') => Some(KeyAction::SplitRight),
                Key::Char('t' | 'T') => Some(KeyAction::NewTab),
                Key::Char('w' | 'W') => Some(KeyAction::CloseTab),
                Key::Char('c' | 'C') => Some(KeyAction::Copy),
                Key::Char('v' | 'V') => Some(KeyAction::Paste),
                Key::Char('f' | 'F') => Some(KeyAction::OpenSearch),
                Key::Char('k' | 'K') => Some(KeyAction::ClearScrollback),
                Key::Left => Some(KeyAction::FocusLeftPane),
                Key::Right => Some(KeyAction::FocusRightPane),
                Key::Tab => Some(KeyAction::PrevTab),
                _ => None,
            };
        }
        if key == Key::Tab {
            return Some(KeyAction::NextTab);
        }
    }

    if mods.shift && !mods.ctrl && !mods.alt && !mods.cmd {
        match key {
            Key::Left => return Some(KeyAction::PrevTab),
            Key::Right => return Some(KeyAction::NextTab),
            Key::PageUp if !mode.alt_screen => return Some(KeyAction::ScrollPageUp),
            Key::PageDown if !mode.alt_screen => return Some(KeyAction::ScrollPageDown),
            Key::Up if !mode.alt_screen => return Some(KeyAction::ScrollLines(1)),
            Key::Down if !mode.alt_screen => return Some(KeyAction::ScrollLines(-1)),
            _ => {}
        }
    }

    None
}

fn translate_linux_swapped_shortcut(
    key: Key,
    mods: Modifiers,
    mode: TermKeyMode,
    has_selection: bool,
) -> Option<KeyAction> {
    if mods.ctrl && !mods.cmd && !mods.alt {
        if mods.shift {
            return match key {
                Key::Char('e' | 'E') => Some(KeyAction::SplitRight),
                Key::Char('t' | 'T') => Some(KeyAction::NewTab),
                Key::Char('w' | 'W') => Some(KeyAction::CloseTab),
                Key::Char('c' | 'C') => Some(KeyAction::Copy),
                Key::Char('v' | 'V') => Some(KeyAction::Paste),
                Key::Char('f' | 'F') => Some(KeyAction::OpenSearch),
                Key::Char('k' | 'K') => Some(KeyAction::ClearScrollback),
                Key::Char('=' | '+') => Some(KeyAction::FontSizeIncrease),
                Key::Char(',') => Some(KeyAction::OpenSettings),
                Key::Left => Some(KeyAction::FocusLeftPane),
                Key::Right => Some(KeyAction::FocusRightPane),
                Key::Tab => Some(KeyAction::PrevTab),
                _ => None,
            };
        }
        match key {
            Key::Char('c' | 'C') if has_selection => return Some(KeyAction::Copy),
            Key::Char('v' | 'V') => return Some(KeyAction::Paste),
            Key::Char('f' | 'F') => return Some(KeyAction::OpenSearch),
            Key::Char('=' | '+') => return Some(KeyAction::FontSizeIncrease),
            Key::Char('-') => return Some(KeyAction::FontSizeDecrease),
            Key::Char('0') => return Some(KeyAction::FontSizeReset),
            Key::Char(',') => return Some(KeyAction::OpenSettings),
            Key::Tab => return Some(KeyAction::NextTab),
            _ => {}
        }
        if !mode.alt_screen {
            return match key {
                Key::Left => Some(KeyAction::SendBytes(vec![0x1b, b'b'])),
                Key::Right => Some(KeyAction::SendBytes(vec![0x1b, b'f'])),
                Key::Backspace => Some(KeyAction::SendBytes(vec![0x1b, 0x7f])),
                Key::Delete => Some(KeyAction::SendBytes(vec![0x1b, b'd'])),
                _ => None,
            };
        }
        return None;
    }

    if mods.shift && !mods.ctrl && !mods.alt && !mods.cmd {
        match key {
            Key::Left => return Some(KeyAction::PrevTab),
            Key::Right => return Some(KeyAction::NextTab),
            Key::PageUp if !mode.alt_screen => return Some(KeyAction::ScrollPageUp),
            Key::PageDown if !mode.alt_screen => return Some(KeyAction::ScrollPageDown),
            Key::Up if !mode.alt_screen => return Some(KeyAction::ScrollLines(1)),
            Key::Down if !mode.alt_screen => return Some(KeyAction::ScrollLines(-1)),
            _ => {}
        }
    }

    if mods.cmd && !mods.ctrl && !mods.alt {
        if !mods.shift {
            return match key {
                Key::Char(c @ '1'..='9') => {
                    Some(KeyAction::SelectTab((c as usize) - ('1' as usize)))
                }
                Key::Char(',') => Some(KeyAction::OpenSettings),
                Key::Tab => Some(KeyAction::NextTab),
                _ => None,
            };
        }
        return match key {
            Key::Tab | Key::Left => Some(KeyAction::PrevTab),
            Key::Right => Some(KeyAction::NextTab),
            Key::Char('e' | 'E') => Some(KeyAction::SplitRight),
            _ => None,
        };
    }

    None
}

fn translate_cmd_editing(key: Key, mods: Modifiers, cmd_d_sends_eof: bool) -> KeyAction {
    if mods.ctrl || mods.alt || mods.shift {
        return KeyAction::None;
    }
    match key {
        Key::Backspace => KeyAction::SendBytes(vec![0x15]),
        Key::Delete => KeyAction::SendBytes(vec![0x0b]),
        Key::Left => KeyAction::SendBytes(vec![0x01]),
        Key::Right => KeyAction::SendBytes(vec![0x05]),
        Key::Char('d' | 'D') if cmd_d_sends_eof => KeyAction::SendBytes(vec![0x04]),
        Key::Char('z' | 'Z') => KeyAction::SendBytes(vec![0x1f]),
        _ => KeyAction::None,
    }
}

fn translate_kitty_key(
    key: Key,
    mods: Modifiers,
    mode: TermKeyMode,
    event_type: KeyEventType,
    text: Option<&str>,
) -> KeyAction {
    let mod_bits = u8::from(mods.shift)
        | (u8::from(mods.alt) << 1)
        | (u8::from(mods.ctrl) << 2)
        | (u8::from(mods.cmd) << 3);
    let mod_param = 1 + mod_bits;

    let report_ev =
        (mode.kitty_flags & KITTY_REPORT_EVENTS) != 0 && event_type != KeyEventType::Press;
    let mod_part: Option<String> = if mod_param == 1 && !report_ev {
        None
    } else if report_ev {
        let ev_code = match event_type {
            KeyEventType::Press => 1,
            KeyEventType::Repeat => 2,
            KeyEventType::Release => 3,
        };
        Some(format!("{mod_param}:{ev_code}"))
    } else {
        Some(mod_param.to_string())
    };

    let disambiguate = (mode.kitty_flags & KITTY_DISAMBIGUATE) != 0;
    let report_all = (mode.kitty_flags & KITTY_REPORT_ALL_KEYS) != 0;
    let report_alt = (mode.kitty_flags & KITTY_REPORT_ALTERNATE) != 0;
    let report_text = (mode.kitty_flags & KITTY_REPORT_TEXT) != 0;

    match key {
        Key::Escape => {
            if disambiguate || report_all || mod_part.is_some() {
                KeyAction::SendBytes(kitty_csi_u(27, mod_part.as_deref(), None))
            } else {
                KeyAction::SendBytes(vec![0x1b])
            }
        }
        Key::Enter => {
            if mod_part.is_some() || report_all {
                KeyAction::SendBytes(kitty_csi_u(13, mod_part.as_deref(), None))
            } else {
                KeyAction::SendBytes(vec![b'\r'])
            }
        }
        Key::Tab => {
            if mod_part.is_some() || report_all {
                KeyAction::SendBytes(kitty_csi_u(9, mod_part.as_deref(), None))
            } else {
                KeyAction::SendBytes(vec![b'\t'])
            }
        }
        Key::Backspace => {
            if mod_part.is_some() || report_all {
                KeyAction::SendBytes(kitty_csi_u(127, mod_part.as_deref(), None))
            } else {
                KeyAction::SendBytes(vec![0x7f])
            }
        }
        Key::Up => KeyAction::SendBytes(kitty_cursor(
            b'A',
            mod_part.as_deref(),
            mode.app_cursor,
            report_all,
        )),
        Key::Down => KeyAction::SendBytes(kitty_cursor(
            b'B',
            mod_part.as_deref(),
            mode.app_cursor,
            report_all,
        )),
        Key::Right => KeyAction::SendBytes(kitty_cursor(
            b'C',
            mod_part.as_deref(),
            mode.app_cursor,
            report_all,
        )),
        Key::Left => KeyAction::SendBytes(kitty_cursor(
            b'D',
            mod_part.as_deref(),
            mode.app_cursor,
            report_all,
        )),
        Key::Home => KeyAction::SendBytes(kitty_cursor(
            b'H',
            mod_part.as_deref(),
            mode.app_cursor,
            report_all,
        )),
        Key::End => KeyAction::SendBytes(kitty_cursor(
            b'F',
            mod_part.as_deref(),
            mode.app_cursor,
            report_all,
        )),
        Key::Insert => KeyAction::SendBytes(kitty_csi_tilde(2, mod_part.as_deref())),
        Key::Delete => KeyAction::SendBytes(kitty_csi_tilde(3, mod_part.as_deref())),
        Key::PageUp => KeyAction::SendBytes(kitty_csi_tilde(5, mod_part.as_deref())),
        Key::PageDown => KeyAction::SendBytes(kitty_csi_tilde(6, mod_part.as_deref())),
        Key::F(n) => translate_kitty_fn_key(n, mod_part.as_deref(), disambiguate, report_all),
        Key::Char(c) => {
            if event_type == KeyEventType::Release && !report_all && mod_bits == 0 {
                return KeyAction::None;
            }
            if !mods.ctrl && !mods.alt && !mods.cmd && !report_all {
                if let Some(t) = text.filter(|t| !t.is_empty()) {
                    return KeyAction::SendBytes(t.as_bytes().to_vec());
                }
                let mut buf = [0u8; 4];
                return KeyAction::SendBytes(c.encode_utf8(&mut buf).as_bytes().to_vec());
            }

            let (base, shifted) = if mods.shift && c.is_ascii_uppercase() {
                (c.to_ascii_lowercase(), Some(c))
            } else {
                (c, None)
            };
            let mut key_field = (base as u32).to_string();
            if report_alt && let Some(sh) = shifted {
                key_field.push(':');
                key_field.push_str(&(sh as u32).to_string());
            }

            let assoc_text =
                if report_text && event_type != KeyEventType::Release && !mods.ctrl && !mods.cmd {
                    let mut cps = Vec::new();
                    if let Some(t) = text.filter(|t| !t.is_empty()) {
                        for ch in t.chars().filter(|ch| !ch.is_control()) {
                            cps.push((ch as u32).to_string());
                        }
                    } else if !mods.alt && !c.is_control() {
                        cps.push((c as u32).to_string());
                    }
                    (!cps.is_empty()).then(|| cps.join(":"))
                } else {
                    None
                };

            let mut seq = format!("\x1b[{key_field}");
            if let Some(mp) = mod_part.as_deref() {
                seq.push(';');
                seq.push_str(mp);
                if let Some(txt) = assoc_text {
                    seq.push(';');
                    seq.push_str(&txt);
                }
            } else if let Some(txt) = assoc_text {
                seq.push_str(";1;");
                seq.push_str(&txt);
            }
            seq.push('u');
            KeyAction::SendBytes(seq.into_bytes())
        }
    }
}

fn kitty_csi_u(code: u32, mod_part: Option<&str>, assoc_text: Option<&str>) -> Vec<u8> {
    let mut seq = format!("\x1b[{code}");
    if let Some(mp) = mod_part {
        seq.push(';');
        seq.push_str(mp);
        if let Some(txt) = assoc_text {
            seq.push(';');
            seq.push_str(txt);
        }
    } else if let Some(txt) = assoc_text {
        seq.push_str(";1;");
        seq.push_str(txt);
    }
    seq.push('u');
    seq.into_bytes()
}

fn kitty_cursor(letter: u8, mod_part: Option<&str>, app_cursor: bool, report_all: bool) -> Vec<u8> {
    match mod_part {
        Some(mp) => format!("\x1b[1;{mp}{}", letter as char).into_bytes(),
        None if report_all => vec![0x1b, b'[', letter],
        None => csi_or_ss3_cursor(letter, 1, app_cursor),
    }
}

fn kitty_csi_tilde(code: u8, mod_part: Option<&str>) -> Vec<u8> {
    match mod_part {
        Some(mp) => format!("\x1b[{code};{mp}~").into_bytes(),
        None => format!("\x1b[{code}~").into_bytes(),
    }
}

fn translate_kitty_fn_key(
    n: u8,
    mod_part: Option<&str>,
    disambiguate: bool,
    report_all: bool,
) -> KeyAction {
    if n == 3 {
        if mod_part.is_some() || disambiguate || report_all {
            return KeyAction::SendBytes(kitty_csi_tilde(13, mod_part));
        }
        return KeyAction::SendBytes(b"\x1bOR".to_vec());
    }
    let letter = match n {
        1 => Some(b'P'),
        2 => Some(b'Q'),
        4 => Some(b'S'),
        _ => None,
    };
    if let Some(l) = letter {
        let bytes = match mod_part {
            Some(mp) => format!("\x1b[1;{mp}{}", l as char).into_bytes(),
            None if report_all => vec![0x1b, b'[', l],
            None => vec![0x1b, b'O', l],
        };
        return KeyAction::SendBytes(bytes);
    }

    let csi_code = match n {
        5 => Some(15),
        6 => Some(17),
        7 => Some(18),
        8 => Some(19),
        9 => Some(20),
        10 => Some(21),
        11 => Some(23),
        12 => Some(24),
        _ => None,
    };
    match csi_code {
        Some(code) => KeyAction::SendBytes(kitty_csi_tilde(code, mod_part)),
        None => KeyAction::None,
    }
}

fn translate_terminal_key(key: Key, mods: Modifiers, mode: TermKeyMode) -> KeyAction {
    if mods.alt && !mods.ctrl && !mods.shift {
        match key {
            Key::Left => return KeyAction::SendBytes(vec![0x1b, b'b']),
            Key::Right => return KeyAction::SendBytes(vec![0x1b, b'f']),
            Key::Backspace => return KeyAction::SendBytes(vec![0x1b, 0x7f]),
            Key::Delete => return KeyAction::SendBytes(vec![0x1b, b'd']),
            _ => {}
        }
    }

    let mod_param =
        1 + u8::from(mods.shift) + if mods.alt { 2 } else { 0 } + if mods.ctrl { 4 } else { 0 };

    match key {
        Key::Up => KeyAction::SendBytes(csi_or_ss3_cursor(b'A', mod_param, mode.app_cursor)),
        Key::Down => KeyAction::SendBytes(csi_or_ss3_cursor(b'B', mod_param, mode.app_cursor)),
        Key::Right => KeyAction::SendBytes(csi_or_ss3_cursor(b'C', mod_param, mode.app_cursor)),
        Key::Left => KeyAction::SendBytes(csi_or_ss3_cursor(b'D', mod_param, mode.app_cursor)),
        Key::Home => KeyAction::SendBytes(csi_or_ss3_cursor(b'H', mod_param, mode.app_cursor)),
        Key::End => KeyAction::SendBytes(csi_or_ss3_cursor(b'F', mod_param, mode.app_cursor)),
        Key::Insert => KeyAction::SendBytes(csi_tilde(2, mod_param)),
        Key::Delete => KeyAction::SendBytes(csi_tilde(3, mod_param)),
        Key::PageUp => KeyAction::SendBytes(csi_tilde(5, mod_param)),
        Key::PageDown => KeyAction::SendBytes(csi_tilde(6, mod_param)),
        Key::F(n) => translate_fn_key(n, mod_param),
        Key::Enter => KeyAction::SendBytes(if mods.alt && !mods.ctrl {
            vec![0x1b, b'\r']
        } else {
            vec![b'\r']
        }),
        Key::Backspace => KeyAction::SendBytes(if mods.ctrl { vec![0x08] } else { vec![0x7f] }),
        Key::Tab => {
            if mods.shift && !mods.ctrl && !mods.alt {
                KeyAction::SendBytes(vec![0x1b, b'[', b'Z'])
            } else if mods.alt && !mods.ctrl && !mods.shift {
                KeyAction::SendBytes(vec![0x1b, b'\t'])
            } else {
                KeyAction::SendBytes(vec![b'\t'])
            }
        }
        Key::Escape => KeyAction::SendBytes(if mods.alt && !mods.ctrl && !mods.shift {
            vec![0x1b, 0x1b]
        } else {
            vec![0x1b]
        }),
        Key::Char(c) => translate_char_key(c, mods),
    }
}

fn csi_or_ss3_cursor(letter: u8, mod_param: u8, app_cursor: bool) -> Vec<u8> {
    if mod_param == 1 {
        vec![0x1b, if app_cursor { b'O' } else { b'[' }, letter]
    } else {
        format!("\x1b[1;{mod_param}{}", letter as char).into_bytes()
    }
}

fn csi_tilde(code: u8, mod_param: u8) -> Vec<u8> {
    if mod_param == 1 {
        format!("\x1b[{code}~").into_bytes()
    } else {
        format!("\x1b[{code};{mod_param}~").into_bytes()
    }
}

fn translate_fn_key(n: u8, mod_param: u8) -> KeyAction {
    let ss3_letter = match n {
        1 => Some(b'P'),
        2 => Some(b'Q'),
        3 => Some(b'R'),
        4 => Some(b'S'),
        _ => None,
    };
    if let Some(letter) = ss3_letter {
        let bytes = if mod_param == 1 {
            vec![0x1b, b'O', letter]
        } else {
            format!("\x1b[1;{mod_param}{}", letter as char).into_bytes()
        };
        return KeyAction::SendBytes(bytes);
    }

    let csi_code = match n {
        5 => Some(15),
        6 => Some(17),
        7 => Some(18),
        8 => Some(19),
        9 => Some(20),
        10 => Some(21),
        11 => Some(23),
        12 => Some(24),
        _ => None,
    };
    match csi_code {
        Some(code) => KeyAction::SendBytes(csi_tilde(code, mod_param)),
        None => KeyAction::None,
    }
}

fn translate_char_key(c: char, mods: Modifiers) -> KeyAction {
    if mods.ctrl {
        let Some(byte) = ctrl_char(c) else {
            return KeyAction::None;
        };
        return if mods.alt {
            KeyAction::SendBytes(vec![0x1b, byte])
        } else {
            KeyAction::SendBytes(vec![byte])
        };
    }

    let mut buf = [0u8; 4];
    let encoded = c.encode_utf8(&mut buf).as_bytes();
    if mods.alt {
        let mut bytes = Vec::with_capacity(1 + encoded.len());
        bytes.push(0x1b);
        bytes.extend_from_slice(encoded);
        KeyAction::SendBytes(bytes)
    } else {
        KeyAction::SendBytes(encoded.to_vec())
    }
}

fn ctrl_char(c: char) -> Option<u8> {
    match c {
        'a'..='z' => Some((c as u8) - b'a' + 1),
        'A'..='Z' => Some((c as u8) - b'A' + 1),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '-' | '/' => Some(0x1f),
        ' ' | '@' => Some(0x00),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_MODS: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
        cmd: false,
    };

    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        ..NO_MODS
    };
    const ALT: Modifiers = Modifiers {
        alt: true,
        ..NO_MODS
    };
    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..NO_MODS
    };
    const CMD: Modifiers = Modifiers {
        cmd: true,
        ..NO_MODS
    };
    const CTRL_SHIFT: Modifiers = Modifiers {
        ctrl: true,
        shift: true,
        ..NO_MODS
    };
    const CMD_SHIFT: Modifiers = Modifiers {
        cmd: true,
        shift: true,
        ..NO_MODS
    };
    const CMD_ALT: Modifiers = Modifiers {
        cmd: true,
        alt: true,
        ..NO_MODS
    };

    fn tr(key: Key, mods: Modifiers) -> KeyAction {
        translate_key(
            key,
            mods,
            TermKeyMode::default(),
            false,
            KeymapOptions::default(),
        )
    }

    fn tr_linux(key: Key, mods: Modifiers) -> KeyAction {
        translate_key(
            key,
            mods,
            TermKeyMode::default(),
            false,
            KeymapOptions {
                cmd_c_sends_sigint_without_selection: true,
                keymap_profile: KeymapProfile::Linux,
            },
        )
    }

    fn bytes(b: &[u8]) -> KeyAction {
        KeyAction::SendBytes(b.to_vec())
    }

    #[test]
    fn tab_and_window_shortcuts() {
        assert_eq!(tr(Key::Char('t'), CMD), KeyAction::NewTab);
        assert_eq!(tr(Key::Char('w'), CMD), KeyAction::CloseTab);
        assert_eq!(tr(Key::Tab, CTRL), KeyAction::NextTab);
        assert_eq!(tr(Key::Right, CMD_SHIFT), KeyAction::NextTab);
        assert_eq!(tr(Key::Char(']'), CMD_SHIFT), KeyAction::NextTab);
        assert_eq!(tr(Key::Char('}'), CMD_SHIFT), KeyAction::NextTab);
        assert_eq!(tr(Key::Tab, CTRL_SHIFT), KeyAction::PrevTab);
        assert_eq!(tr(Key::Left, CMD_SHIFT), KeyAction::PrevTab);
        assert_eq!(tr(Key::Char('['), CMD_SHIFT), KeyAction::PrevTab);
        assert_eq!(tr(Key::Char('{'), CMD_SHIFT), KeyAction::PrevTab);
        assert_eq!(tr(Key::Char('h'), CMD), KeyAction::HideWindow);

        for (i, ch) in ('1'..='9').enumerate() {
            assert_eq!(tr(Key::Char(ch), CMD), KeyAction::SelectTab(i));
        }

        // Pure macOS profile passes Ctrl+Shift+T/W/C/V/E/Arrows through to the terminal instead of intercepting as UI actions.
        assert_eq!(tr(Key::Char('T'), CTRL_SHIFT), bytes(b"\x14"));
        assert_eq!(tr(Key::Char('W'), CTRL_SHIFT), bytes(b"\x17"));
        assert_eq!(tr(Key::Char('C'), CTRL_SHIFT), bytes(b"\x03"));
        assert_eq!(tr(Key::Char('V'), CTRL_SHIFT), bytes(b"\x16"));
        assert_eq!(tr(Key::Char('E'), CTRL_SHIFT), bytes(b"\x05"));
        assert_eq!(tr(Key::Left, CTRL_SHIFT), bytes(b"\x1b[1;6D"));
        assert_eq!(tr(Key::Right, CTRL_SHIFT), bytes(b"\x1b[1;6C"));
    }

    #[test]
    fn clipboard_and_sigint() {
        let mode = TermKeyMode::default();
        let sigint_opts = KeymapOptions {
            cmd_c_sends_sigint_without_selection: true,
            ..KeymapOptions::default()
        };
        let no_sigint_opts = KeymapOptions {
            cmd_c_sends_sigint_without_selection: false,
            ..KeymapOptions::default()
        };

        assert_eq!(tr(Key::Char('v'), CMD), KeyAction::Paste);
        assert_eq!(tr_linux(Key::Char('c'), CTRL_SHIFT), KeyAction::Copy);
        assert_eq!(tr_linux(Key::Char('V'), CTRL_SHIFT), KeyAction::Paste);

        // Cmd+C with selection always copies regardless of option.
        assert_eq!(
            translate_key(Key::Char('c'), CMD, mode, true, sigint_opts),
            KeyAction::Copy
        );
        assert_eq!(
            translate_key(Key::Char('c'), CMD, mode, true, no_sigint_opts),
            KeyAction::Copy
        );

        // Cmd+C without selection obeys cmd_c_sends_sigint_without_selection.
        assert_eq!(
            translate_key(Key::Char('c'), CMD, mode, false, sigint_opts),
            bytes(b"\x03")
        );
        assert_eq!(
            translate_key(Key::Char('c'), CMD, mode, false, no_sigint_opts),
            KeyAction::None
        );
    }

    #[test]
    fn scrollback_respects_alt_screen() {
        let normal = TermKeyMode::default();
        let alt_screen = TermKeyMode {
            alt_screen: true,
            ..normal
        };
        let opts = KeymapOptions::default();

        assert_eq!(
            translate_key(Key::PageUp, SHIFT, normal, false, opts),
            KeyAction::ScrollPageUp
        );
        assert_eq!(
            translate_key(Key::PageDown, SHIFT, normal, false, opts),
            KeyAction::ScrollPageDown
        );
        assert_eq!(
            translate_key(Key::Up, CMD, normal, false, opts),
            KeyAction::ScrollLines(1)
        );
        assert_eq!(
            translate_key(Key::Down, CMD, normal, false, opts),
            KeyAction::ScrollLines(-1)
        );
        assert_eq!(
            translate_key(Key::PageUp, CMD, normal, false, opts),
            KeyAction::ScrollPageUp
        );
        assert_eq!(
            translate_key(Key::PageDown, CMD, normal, false, opts),
            KeyAction::ScrollPageDown
        );

        // In alt_screen, Shift+PageUp/PageDown pass through as modified xterm CSI sequences,
        // and Cmd+Up/Down/PageUp/PageDown do not scrollback.
        assert_eq!(
            translate_key(Key::PageUp, SHIFT, alt_screen, false, opts),
            bytes(b"\x1b[5;2~")
        );
        assert_eq!(
            translate_key(Key::PageDown, SHIFT, alt_screen, false, opts),
            bytes(b"\x1b[6;2~")
        );
        assert_eq!(
            translate_key(Key::Up, CMD, alt_screen, false, opts),
            KeyAction::None
        );
        assert_eq!(
            translate_key(Key::PageUp, CMD, alt_screen, false, opts),
            KeyAction::None
        );
    }

    #[test]
    fn macos_line_and_word_editing() {
        assert_eq!(tr(Key::Left, ALT), bytes(b"\x1bb"));
        assert_eq!(tr(Key::Right, ALT), bytes(b"\x1bf"));
        assert_eq!(tr(Key::Backspace, ALT), bytes(b"\x1b\x7f"));
        assert_eq!(tr(Key::Delete, ALT), bytes(b"\x1bd"));

        assert_eq!(tr(Key::Backspace, CMD), bytes(b"\x15"));
        assert_eq!(tr(Key::Delete, CMD), bytes(b"\x0b"));
        assert_eq!(tr(Key::Left, CMD), bytes(b"\x01"));
        assert_eq!(tr(Key::Right, CMD), bytes(b"\x05"));
        assert_eq!(tr(Key::Char('z'), CMD), bytes(b"\x1f"));

        // In pure macOS profile, Cmd+D splits pane instead of sending EOF.
        assert_eq!(tr(Key::Char('d'), CMD), KeyAction::SplitRight);

        // In Linux (standard Mac keyboard) profile, Cmd+D sends EOF and line editing matches.
        assert_eq!(tr_linux(Key::Left, ALT), bytes(b"\x1bb"));
        assert_eq!(tr_linux(Key::Backspace, CMD), bytes(b"\x15"));
        assert_eq!(tr_linux(Key::Char('d'), CMD), bytes(b"\x04"));

        // Unhandled Cmd combinations must not leak characters to PTY.
        assert_eq!(tr(Key::Char('q'), CMD), KeyAction::None);
        assert_eq!(tr(Key::Char('d'), CMD_SHIFT), KeyAction::None);
    }

    #[test]
    fn arrows_home_end_normal_and_app_cursor() {
        let normal = TermKeyMode::default();
        let app = TermKeyMode {
            app_cursor: true,
            ..normal
        };
        let opts = KeymapOptions::default();

        for (key, normal_seq, app_seq) in [
            (Key::Up, b"\x1b[A".as_slice(), b"\x1bOA".as_slice()),
            (Key::Down, b"\x1b[B".as_slice(), b"\x1bOB".as_slice()),
            (Key::Right, b"\x1b[C".as_slice(), b"\x1bOC".as_slice()),
            (Key::Left, b"\x1b[D".as_slice(), b"\x1bOD".as_slice()),
            (Key::Home, b"\x1b[H".as_slice(), b"\x1bOH".as_slice()),
            (Key::End, b"\x1b[F".as_slice(), b"\x1bOF".as_slice()),
        ] {
            assert_eq!(
                translate_key(key, NO_MODS, normal, false, opts),
                bytes(normal_seq)
            );
            assert_eq!(
                translate_key(key, NO_MODS, app, false, opts),
                bytes(app_seq)
            );
        }

        // Modified arrows & Home/End use CSI 1;{mod}{letter} even in app_cursor.
        assert_eq!(
            translate_key(Key::Up, SHIFT, app, false, opts),
            bytes(b"\x1b[1;2A")
        );
        assert_eq!(
            translate_key(Key::Left, CTRL, app, false, opts),
            bytes(b"\x1b[1;5D")
        );
        assert_eq!(
            translate_key(Key::Down, CTRL_SHIFT, normal, false, opts),
            bytes(b"\x1b[1;6B")
        );
        assert_eq!(
            translate_key(
                Key::Home,
                Modifiers {
                    ctrl: true,
                    alt: true,
                    shift: true,
                    cmd: false
                },
                normal,
                false,
                opts
            ),
            bytes(b"\x1b[1;8H")
        );
        assert_eq!(
            translate_key(Key::End, ALT, normal, false, opts),
            bytes(b"\x1b[1;3F")
        );
    }

    #[test]
    fn tilde_keys_and_function_keys() {
        assert_eq!(tr(Key::Insert, NO_MODS), bytes(b"\x1b[2~"));
        assert_eq!(tr(Key::Insert, CTRL), bytes(b"\x1b[2;5~"));
        assert_eq!(tr(Key::Delete, NO_MODS), bytes(b"\x1b[3~"));
        assert_eq!(tr(Key::Delete, SHIFT), bytes(b"\x1b[3;2~"));
        assert_eq!(tr(Key::PageUp, NO_MODS), bytes(b"\x1b[5~"));
        assert_eq!(tr(Key::PageDown, NO_MODS), bytes(b"\x1b[6~"));
        assert_eq!(tr(Key::PageDown, CTRL), bytes(b"\x1b[6;5~"));

        // F1..F4
        assert_eq!(tr(Key::F(1), NO_MODS), bytes(b"\x1bOP"));
        assert_eq!(tr(Key::F(2), NO_MODS), bytes(b"\x1bOQ"));
        assert_eq!(tr(Key::F(3), NO_MODS), bytes(b"\x1bOR"));
        assert_eq!(tr(Key::F(4), NO_MODS), bytes(b"\x1bOS"));
        assert_eq!(tr(Key::F(1), SHIFT), bytes(b"\x1b[1;2P"));
        assert_eq!(tr(Key::F(4), CTRL), bytes(b"\x1b[1;5S"));

        // F5..F12
        let fn_codes = [
            (5, 15),
            (6, 17),
            (7, 18),
            (8, 19),
            (9, 20),
            (10, 21),
            (11, 23),
            (12, 24),
        ];
        for (n, code) in fn_codes {
            assert_eq!(
                tr(Key::F(n), NO_MODS),
                bytes(format!("\x1b[{code}~").as_bytes())
            );
            assert_eq!(
                tr(Key::F(n), ALT),
                bytes(format!("\x1b[{code};3~").as_bytes())
            );
        }

        assert_eq!(tr(Key::F(0), NO_MODS), KeyAction::None);
        assert_eq!(tr(Key::F(13), NO_MODS), KeyAction::None);
    }

    #[test]
    fn basic_control_and_meta_chars() {
        assert_eq!(tr(Key::Enter, NO_MODS), bytes(b"\r"));
        assert_eq!(tr(Key::Backspace, NO_MODS), bytes(b"\x7f"));
        assert_eq!(tr(Key::Tab, NO_MODS), bytes(b"\t"));
        assert_eq!(tr(Key::Tab, SHIFT), bytes(b"\x1b[Z"));
        assert_eq!(tr(Key::Escape, NO_MODS), bytes(b"\x1b"));

        assert_eq!(tr(Key::Char('a'), NO_MODS), bytes(b"a"));
        assert_eq!(tr(Key::Char('a'), CTRL), bytes(b"\x01"));
        assert_eq!(tr(Key::Char('c'), CTRL), bytes(b"\x03"));
        assert_eq!(tr(Key::Char('Z'), CTRL), bytes(b"\x1a"));
        assert_eq!(tr(Key::Char('['), CTRL), bytes(b"\x1b"));
        assert_eq!(tr(Key::Char('\\'), CTRL), bytes(b"\x1c"));
        assert_eq!(tr(Key::Char(']'), CTRL), bytes(b"\x1d"));
        assert_eq!(tr(Key::Char('^'), CTRL), bytes(b"\x1e"));
        assert_eq!(tr(Key::Char('6'), CTRL), bytes(b"\x1e"));
        assert_eq!(tr(Key::Char('_'), CTRL), bytes(b"\x1f"));
        assert_eq!(tr(Key::Char('-'), CTRL), bytes(b"\x1f"));
        assert_eq!(tr(Key::Char('/'), CTRL), bytes(b"\x1f"));
        assert_eq!(tr(Key::Char(' '), CTRL), bytes(b"\x00"));
        assert_eq!(tr(Key::Char('1'), CTRL), KeyAction::None);

        // Alt + Char sends ESC + UTF-8 bytes
        assert_eq!(tr(Key::Char('x'), ALT), bytes(b"\x1bx"));
        assert_eq!(tr(Key::Char('č'), ALT), bytes("\x1bč".as_bytes()));

        // Ctrl + Alt + Char sends ESC + control byte
        assert_eq!(
            tr(
                Key::Char('a'),
                Modifiers {
                    ctrl: true,
                    alt: true,
                    shift: false,
                    cmd: false
                }
            ),
            bytes(b"\x1b\x01")
        );
    }

    #[test]
    fn paste_formatting() {
        assert_eq!(format_paste("hello\r\nworld\n!", false), b"hello\rworld\r!");
        assert_eq!(
            format_paste("a\tb\x03c\x04d\x1be\x00f\x7fg\nh", false),
            b"a\tbcdefg\rh"
        );
        assert_eq!(
            format_paste("hello\nworld", true),
            b"\x1b[200~hello\nworld\x1b[201~"
        );
        // Strips embedded bracketed-paste end sequences (including nested attempts).
        assert_eq!(
            format_paste("echo hi\x1b[201~; rm -rf", true),
            b"\x1b[200~echo hi; rm -rf\x1b[201~"
        );
        assert_eq!(
            format_paste("a\x1b[2\x1b[201~01~b", true),
            b"\x1b[200~ab\x1b[201~"
        );
        assert_eq!(
            format_paste("x\x1by\x03z\u{9b}w", true),
            b"\x1b[200~xyzw\x1b[201~"
        );
    }

    #[test]
    fn mouse_sgr_and_legacy_encoding() {
        assert_eq!(
            encode_mouse_event(
                MouseButton::Left,
                MouseEventKind::Press,
                0,
                0,
                NO_MODS,
                true
            ),
            b"\x1b[<0;1;1M"
        );
        assert_eq!(
            encode_mouse_event(
                MouseButton::Left,
                MouseEventKind::Release,
                9,
                4,
                NO_MODS,
                true
            ),
            b"\x1b[<0;10;5m"
        );
        assert_eq!(
            encode_mouse_event(MouseButton::Right, MouseEventKind::Drag, 3, 2, CTRL, true),
            b"\x1b[<50;4;3M"
        );
        assert_eq!(
            encode_mouse_event(
                MouseButton::WheelUp,
                MouseEventKind::Press,
                4,
                5,
                SHIFT,
                true
            ),
            b"\x1b[<68;5;6M"
        );
        assert_eq!(
            encode_mouse_event(MouseButton::None, MouseEventKind::Move, 1, 1, NO_MODS, true),
            b"\x1b[<35;2;2M"
        );
        // Legacy X10 encoding
        assert_eq!(
            encode_mouse_event(
                MouseButton::Left,
                MouseEventKind::Press,
                0,
                0,
                NO_MODS,
                false
            ),
            vec![0x1b, b'[', b'M', 32, 33, 33]
        );
        assert_eq!(
            encode_mouse_event(
                MouseButton::Left,
                MouseEventKind::Release,
                0,
                0,
                NO_MODS,
                false
            ),
            vec![0x1b, b'[', b'M', 35, 33, 33]
        );
    }

    #[test]
    fn alt_scroll_encoding() {
        assert_eq!(encode_alt_scroll(0, true), b"");
        assert_eq!(encode_alt_scroll(2, true), b"\x1bOA\x1bOA");
        assert_eq!(encode_alt_scroll(-2, false), b"\x1b[B\x1b[B");
    }

    #[test]
    fn font_zoom_and_settings_shortcuts() {
        assert_eq!(tr(Key::Char('='), CMD), KeyAction::FontSizeIncrease);
        assert_eq!(tr(Key::Char('+'), CMD), KeyAction::FontSizeIncrease);
        assert_eq!(tr(Key::Char('+'), CMD_SHIFT), KeyAction::FontSizeIncrease);
        assert_eq!(tr(Key::Char('='), CMD_SHIFT), KeyAction::FontSizeIncrease);
        assert_eq!(tr(Key::Char('-'), CMD), KeyAction::FontSizeDecrease);
        assert_eq!(tr(Key::Char('0'), CMD), KeyAction::FontSizeReset);
        assert_eq!(tr(Key::Char(','), CMD), KeyAction::OpenSettings);
        assert_eq!(tr(Key::Char('k'), CMD), KeyAction::ClearScrollback);
        assert_eq!(
            tr_linux(Key::Char('K'), CTRL_SHIFT),
            KeyAction::ClearScrollback
        );
        assert_eq!(tr_linux(Key::Char('T'), CMD_SHIFT), KeyAction::NewTab);
        assert_eq!(tr_linux(Key::Char('W'), CMD_SHIFT), KeyAction::CloseTab);
        assert_eq!(tr_linux(Key::Char('C'), CMD_SHIFT), KeyAction::Copy);
        assert_eq!(tr_linux(Key::Char('V'), CMD_SHIFT), KeyAction::Paste);
        assert_eq!(
            tr_linux(Key::Char('K'), CMD_SHIFT),
            KeyAction::ClearScrollback
        );
        assert_eq!(tr(Key::Up, SHIFT), bytes(b"\x1b[1;2A"));
        assert_eq!(tr(Key::Down, SHIFT), bytes(b"\x1b[1;2B"));
    }

    #[test]
    fn linux_swapped_profile_emulates_linux_and_yakuake() {
        let normal = TermKeyMode::default();
        let alt_screen = TermKeyMode {
            alt_screen: true,
            ..normal
        };
        let linux_opts = KeymapOptions {
            cmd_c_sends_sigint_without_selection: true,
            keymap_profile: KeymapProfile::LinuxSwapped,
        };
        let tr_linux = |key: Key, mods: Modifiers, mode: TermKeyMode, has_sel: bool| {
            translate_key(key, mods, mode, has_sel, linux_opts)
        };

        // Physical Ctrl arrives as `mods.cmd`; standard control bytes pass through to PTY.
        assert_eq!(tr_linux(Key::Char('d'), CMD, normal, false), bytes(b"\x04"));
        assert_eq!(tr_linux(Key::Char('c'), CMD, normal, false), bytes(b"\x03"));
        assert_eq!(tr_linux(Key::Char('c'), CMD, normal, true), KeyAction::Copy);
        assert_eq!(tr_linux(Key::Char('z'), CMD, normal, false), bytes(b"\x1a"));
        assert_eq!(tr_linux(Key::Char('r'), CMD, normal, false), bytes(b"\x12"));
        assert_eq!(tr_linux(Key::Char('w'), CMD, normal, false), bytes(b"\x17"));
        assert_eq!(tr_linux(Key::Char('l'), CMD, normal, false), bytes(b"\x0c"));
        assert_eq!(tr_linux(Key::Char('q'), CMD, normal, false), bytes(b"\x11"));
        assert_eq!(tr_linux(Key::Char('h'), CMD, normal, false), bytes(b"\x08"));
        assert_eq!(tr_linux(Key::Char('t'), CMD, normal, false), bytes(b"\x14"));
        assert_eq!(
            tr_linux(Key::Char('v'), CMD, normal, false),
            KeyAction::Paste
        );
        assert_eq!(
            tr_linux(Key::Char('v'), CMD, alt_screen, false),
            KeyAction::Paste
        );
        assert_eq!(
            tr_linux(
                Key::Char('a'),
                Modifiers {
                    cmd: true,
                    alt: true,
                    ..NO_MODS
                },
                normal,
                false,
            ),
            bytes(b"\x1b\x01")
        );

        // Physical Ctrl+Shift arrives as `CMD_SHIFT` -> Yakuake UI actions.
        assert_eq!(
            tr_linux(Key::Char('T'), CMD_SHIFT, normal, false),
            KeyAction::NewTab
        );
        assert_eq!(
            tr_linux(Key::Char('W'), CMD_SHIFT, normal, false),
            KeyAction::CloseTab
        );
        assert_eq!(
            tr_linux(Key::Char('C'), CMD_SHIFT, normal, false),
            KeyAction::Copy
        );
        assert_eq!(
            tr_linux(Key::Char('V'), CMD_SHIFT, normal, false),
            KeyAction::Paste
        );
        assert_eq!(
            tr_linux(Key::Char('K'), CMD_SHIFT, normal, false),
            KeyAction::ClearScrollback
        );
        assert_eq!(
            tr_linux(Key::Char('+'), CMD_SHIFT, normal, false),
            KeyAction::FontSizeIncrease
        );
        assert_eq!(
            tr_linux(Key::Char(','), CMD_SHIFT, normal, false),
            KeyAction::OpenSettings
        );
        assert_eq!(tr_linux(Key::Tab, CMD, normal, false), KeyAction::NextTab);
        assert_eq!(
            tr_linux(Key::Tab, CMD_SHIFT, normal, false),
            KeyAction::PrevTab
        );

        // Physical Ctrl+Left/Right/BS/Del word navigation in shell; xterm CSI in alt_screen.
        assert_eq!(tr_linux(Key::Left, CMD, normal, false), bytes(b"\x1bb"));
        assert_eq!(tr_linux(Key::Right, CMD, normal, false), bytes(b"\x1bf"));
        assert_eq!(
            tr_linux(Key::Backspace, CMD, normal, false),
            bytes(b"\x1b\x7f")
        );
        assert_eq!(tr_linux(Key::Delete, CMD, normal, false), bytes(b"\x1bd"));

        assert_eq!(
            tr_linux(Key::Left, CMD, alt_screen, false),
            bytes(b"\x1b[1;5D")
        );
        assert_eq!(
            tr_linux(Key::Right, CMD, alt_screen, false),
            bytes(b"\x1b[1;5C")
        );
        assert_eq!(
            tr_linux(Key::Backspace, CMD, alt_screen, false),
            bytes(b"\x08")
        );
        assert_eq!(
            tr_linux(Key::Delete, CMD, alt_screen, false),
            bytes(b"\x1b[3;5~")
        );

        // Yakuake Shift+Left/Right switches tabs even in alt_screen; Shift+Up/Down/Pg scroll outside alt_screen.
        assert_eq!(
            tr_linux(Key::Left, SHIFT, normal, false),
            KeyAction::PrevTab
        );
        assert_eq!(
            tr_linux(Key::Right, SHIFT, alt_screen, false),
            KeyAction::NextTab
        );
        assert_eq!(
            tr_linux(Key::Up, SHIFT, normal, false),
            KeyAction::ScrollLines(1)
        );
        assert_eq!(
            tr_linux(Key::Down, SHIFT, normal, false),
            KeyAction::ScrollLines(-1)
        );
        assert_eq!(
            tr_linux(Key::PageUp, SHIFT, normal, false),
            KeyAction::ScrollPageUp
        );
        assert_eq!(
            tr_linux(Key::Up, SHIFT, alt_screen, false),
            bytes(b"\x1b[1;2A")
        );

        // Physical Ctrl+=/+/-/0/, zoom and settings.
        assert_eq!(
            tr_linux(Key::Char('='), CMD, normal, false),
            KeyAction::FontSizeIncrease
        );
        assert_eq!(
            tr_linux(Key::Char('-'), CMD, normal, false),
            KeyAction::FontSizeDecrease
        );
        assert_eq!(
            tr_linux(Key::Char('0'), CMD, normal, false),
            KeyAction::FontSizeReset
        );
        assert_eq!(
            tr_linux(Key::Char(','), CMD, normal, false),
            KeyAction::OpenSettings
        );

        // Physical Win/Super arrives as `mods.ctrl`: selects tabs 1..9 and never leaks into PTY.
        for (i, ch) in ('1'..='9').enumerate() {
            assert_eq!(
                tr_linux(Key::Char(ch), CTRL, normal, false),
                KeyAction::SelectTab(i)
            );
        }
        assert_eq!(
            tr_linux(Key::Char('x'), CTRL, normal, false),
            KeyAction::None
        );
        assert_eq!(
            tr_linux(Key::Char('d'), CTRL, normal, false),
            KeyAction::None
        );
        assert_eq!(
            tr_linux(Key::Right, CTRL_SHIFT, normal, false),
            KeyAction::NextTab
        );
        assert_eq!(
            tr_linux(Key::Left, CTRL_SHIFT, normal, false),
            KeyAction::PrevTab
        );
    }

    #[test]
    fn split_and_pane_focus_shortcuts() {
        let normal = TermKeyMode::default();
        let alt_screen = TermKeyMode {
            alt_screen: true,
            ..normal
        };
        let mac_opts = KeymapOptions::default();
        let linux_mac_kb_opts = KeymapOptions {
            cmd_c_sends_sigint_without_selection: true,
            keymap_profile: KeymapProfile::Linux,
        };
        let linux_opts = KeymapOptions {
            keymap_profile: KeymapProfile::LinuxSwapped,
            ..KeymapOptions::default()
        };

        // Pure macOS profile: Cmd+D / Cmd+Shift+E split, Cmd+Option+Left/Right and Cmd+[/] focus panes.
        assert_eq!(
            translate_key(Key::Char('d'), CMD, normal, false, mac_opts),
            KeyAction::SplitRight
        );
        assert_eq!(
            translate_key(Key::Char('E'), CMD_SHIFT, normal, false, mac_opts),
            KeyAction::SplitRight
        );
        assert_eq!(
            translate_key(Key::Left, CMD_ALT, normal, false, mac_opts),
            KeyAction::FocusLeftPane
        );
        assert_eq!(
            translate_key(Key::Right, CMD_ALT, alt_screen, false, mac_opts),
            KeyAction::FocusRightPane
        );
        assert_eq!(
            translate_key(Key::Char('['), CMD, normal, false, mac_opts),
            KeyAction::FocusLeftPane
        );
        assert_eq!(
            translate_key(Key::Char(']'), CMD, alt_screen, false, mac_opts),
            KeyAction::FocusRightPane
        );

        // Linux (standard Mac keyboard) profile: Ctrl+Shift+E / Cmd+Shift+E split, Ctrl+Shift+Left/Right focus panes.
        assert_eq!(
            translate_key(Key::Char('e'), CTRL_SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::SplitRight
        );
        assert_eq!(
            translate_key(Key::Char('E'), CMD_SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::SplitRight
        );
        assert_eq!(
            translate_key(Key::Left, CTRL_SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::FocusLeftPane
        );
        assert_eq!(
            translate_key(Key::Right, CTRL_SHIFT, alt_screen, false, linux_mac_kb_opts),
            KeyAction::FocusRightPane
        );
        assert_eq!(
            translate_key(Key::Char('T'), CTRL_SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::NewTab
        );
        assert_eq!(
            translate_key(Key::Char('W'), CTRL_SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::CloseTab
        );
        assert_eq!(
            translate_key(Key::Char('c'), CMD, normal, false, linux_mac_kb_opts),
            bytes(b"\x03")
        );
        assert_eq!(
            translate_key(Key::Left, SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::PrevTab
        );
        assert_eq!(
            translate_key(Key::Right, SHIFT, alt_screen, false, linux_mac_kb_opts),
            KeyAction::NextTab
        );
        assert_eq!(
            translate_key(Key::Up, SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::ScrollLines(1)
        );
        assert_eq!(
            translate_key(Key::Down, SHIFT, normal, false, linux_mac_kb_opts),
            KeyAction::ScrollLines(-1)
        );
        assert_eq!(
            translate_key(Key::Up, SHIFT, alt_screen, false, linux_mac_kb_opts),
            bytes(b"\x1b[1;2A")
        );
        assert_eq!(
            translate_key(Key::Down, SHIFT, alt_screen, false, linux_mac_kb_opts),
            bytes(b"\x1b[1;2B")
        );

        // LinuxSwapped profile: physical Ctrl+Shift (CMD_SHIFT) and physical Super+Shift (CTRL_SHIFT).
        assert_eq!(
            translate_key(Key::Char('E'), CMD_SHIFT, normal, false, linux_opts),
            KeyAction::SplitRight
        );
        assert_eq!(
            translate_key(Key::Char('e'), CTRL_SHIFT, normal, false, linux_opts),
            KeyAction::SplitRight
        );
        assert_eq!(
            translate_key(Key::Left, CMD_SHIFT, normal, false, linux_opts),
            KeyAction::FocusLeftPane
        );
        assert_eq!(
            translate_key(Key::Right, CMD_SHIFT, alt_screen, false, linux_opts),
            KeyAction::FocusRightPane
        );
    }

    #[test]
    fn search_shortcut_across_profiles() {
        let normal = TermKeyMode::default();
        let mac_opts = KeymapOptions::default();
        let linux_opts = KeymapOptions {
            keymap_profile: KeymapProfile::Linux,
            ..KeymapOptions::default()
        };
        let swapped_opts = KeymapOptions {
            keymap_profile: KeymapProfile::LinuxSwapped,
            ..KeymapOptions::default()
        };

        assert_eq!(
            translate_key(Key::Char('f'), CMD, normal, false, mac_opts),
            KeyAction::OpenSearch
        );
        assert_eq!(
            translate_key(Key::Char('f'), CMD, normal, false, linux_opts),
            KeyAction::OpenSearch
        );
        assert_eq!(
            translate_key(Key::Char('F'), CTRL_SHIFT, normal, false, linux_opts),
            KeyAction::OpenSearch
        );
        // Physical Ctrl+Shift+F and Ctrl+F (arriving as CMD_SHIFT / CMD under macOS swap) open search.
        assert_eq!(
            translate_key(Key::Char('F'), CMD_SHIFT, normal, false, swapped_opts),
            KeyAction::OpenSearch
        );
        assert_eq!(
            translate_key(Key::Char('f'), CMD, normal, false, swapped_opts),
            KeyAction::OpenSearch
        );
    }

    #[test]
    fn kitty_keyboard_protocol_disambiguates_modifiers_events_and_preserves_app_shortcuts() {
        let disambig = TermKeyMode {
            kitty_flags: KITTY_DISAMBIGUATE,
            ..TermKeyMode::default()
        };
        let mac_opts = KeymapOptions::default();
        let linux_opts = KeymapOptions {
            keymap_profile: KeymapProfile::Linux,
            ..KeymapOptions::default()
        };

        // Shift+Enter, Ctrl+Enter, Alt+Enter vs bare Enter.
        assert_eq!(
            translate_key(Key::Enter, SHIFT, disambig, false, mac_opts),
            bytes(b"\x1b[13;2u")
        );
        assert_eq!(
            translate_key(Key::Enter, CTRL, disambig, false, mac_opts),
            bytes(b"\x1b[13;5u")
        );
        assert_eq!(
            translate_key(Key::Enter, ALT, disambig, false, mac_opts),
            bytes(b"\x1b[13;3u")
        );
        assert_eq!(
            translate_key(Key::Enter, NO_MODS, disambig, false, mac_opts),
            bytes(b"\r")
        );

        // Ctrl+i, Ctrl+m, Ctrl+[, Escape, Shift+Tab, bare Tab.
        assert_eq!(
            translate_key(Key::Char('i'), CTRL, disambig, false, mac_opts),
            bytes(b"\x1b[105;5u")
        );
        assert_eq!(
            translate_key(Key::Char('m'), CTRL, disambig, false, mac_opts),
            bytes(b"\x1b[109;5u")
        );
        assert_eq!(
            translate_key(Key::Char('['), CTRL, disambig, false, mac_opts),
            bytes(b"\x1b[91;5u")
        );
        assert_eq!(
            translate_key(Key::Escape, NO_MODS, disambig, false, mac_opts),
            bytes(b"\x1b[27u")
        );
        assert_eq!(
            translate_key(Key::Tab, SHIFT, disambig, false, mac_opts),
            bytes(b"\x1b[9;2u")
        );
        assert_eq!(
            translate_key(Key::Tab, NO_MODS, disambig, false, mac_opts),
            bytes(b"\t")
        );

        // Ctrl+Shift+A normalizes base 'a' with Shift bit, plus alternate key when enabled.
        assert_eq!(
            translate_key(Key::Char('A'), CTRL_SHIFT, disambig, false, mac_opts),
            bytes(b"\x1b[97;6u")
        );
        let alt_mode = TermKeyMode {
            kitty_flags: KITTY_DISAMBIGUATE | KITTY_REPORT_ALTERNATE,
            ..TermKeyMode::default()
        };
        assert_eq!(
            translate_key(Key::Char('A'), CTRL_SHIFT, alt_mode, false, mac_opts),
            bytes(b"\x1b[97:65;6u")
        );

        // Repeat and release events; release never triggers app shortcuts like Cmd+W.
        let ev_mode = TermKeyMode {
            kitty_flags: KITTY_DISAMBIGUATE | KITTY_REPORT_EVENTS,
            ..TermKeyMode::default()
        };
        assert_eq!(
            translate_key_event(
                Key::Enter,
                SHIFT,
                ev_mode,
                false,
                mac_opts,
                KeyEventType::Repeat,
                None
            ),
            bytes(b"\x1b[13;2:2u")
        );
        assert_eq!(
            translate_key_event(
                Key::Enter,
                SHIFT,
                ev_mode,
                false,
                mac_opts,
                KeyEventType::Release,
                None
            ),
            bytes(b"\x1b[13;2:3u")
        );
        assert_ne!(
            translate_key_event(
                Key::Char('w'),
                CMD,
                ev_mode,
                false,
                mac_opts,
                KeyEventType::Release,
                None
            ),
            KeyAction::CloseTab
        );

        // Full all-keys + associated text mode.
        let full_mode = TermKeyMode {
            kitty_flags: KITTY_DISAMBIGUATE
                | KITTY_REPORT_EVENTS
                | KITTY_REPORT_ALL_KEYS
                | KITTY_REPORT_TEXT,
            ..TermKeyMode::default()
        };
        assert_eq!(
            translate_key_event(
                Key::Char('a'),
                NO_MODS,
                full_mode,
                false,
                mac_opts,
                KeyEventType::Press,
                Some("a")
            ),
            bytes(b"\x1b[97;1;97u")
        );
        assert_eq!(
            translate_key_event(
                Key::Enter,
                NO_MODS,
                full_mode,
                false,
                mac_opts,
                KeyEventType::Press,
                None
            ),
            bytes(b"\x1b[13u")
        );

        // App shortcuts still work identically in Kitty mode.
        assert_eq!(
            translate_key(Key::Char('t'), CMD, full_mode, false, mac_opts),
            KeyAction::NewTab
        );
        assert_eq!(
            translate_key(Key::Char('c'), CMD, full_mode, true, mac_opts),
            KeyAction::Copy
        );
        assert_eq!(
            translate_key(Key::Char('C'), CTRL_SHIFT, full_mode, false, linux_opts),
            KeyAction::Copy
        );
    }
}
