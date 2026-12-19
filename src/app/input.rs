use alacritty_terminal::term::TermMode;
use winit::event::{ElementState, Ime};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};

use crate::config::KeymapProfile;
use crate::keymap::{
    self, KITTY_DISAMBIGUATE, KITTY_REPORT_ALL_KEYS, KITTY_REPORT_ALTERNATE, KITTY_REPORT_EVENTS,
    KITTY_REPORT_TEXT, Key, KeyAction, KeyEventType, KeymapOptions, Modifiers, TermKeyMode,
};
use crate::terminal::PaneSide;

use super::QuakeApp;

const MAX_SEARCH_QUERY_CHARS: usize = 256;

impl QuakeApp {
    pub(super) fn handle_key_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: &winit::event::KeyEvent,
    ) {
        let event_type = match event.state {
            ElementState::Pressed if event.repeat => KeyEventType::Repeat,
            ElementState::Pressed => KeyEventType::Press,
            ElementState::Released => KeyEventType::Release,
        };

        if self.pending_close.is_some() {
            if event.state == ElementState::Pressed {
                self.handle_close_prompt_key_event(event);
            }
            return;
        }

        if self.search.active {
            if event.state == ElementState::Pressed {
                self.handle_search_key_event(event);
            }
            return;
        }

        let (term_mode, has_selection) = self.tabs.active_tab().map_or_else(
            || (TermKeyMode::default(), false),
            |tab| {
                let m = tab.mode();
                (
                    TermKeyMode {
                        app_cursor: m.contains(TermMode::APP_CURSOR),
                        bracketed_paste: m.contains(TermMode::BRACKETED_PASTE),
                        alt_screen: m.contains(TermMode::ALT_SCREEN),
                        kitty_flags: term_kitty_flags(m),
                    },
                    tab.has_selection(),
                )
            },
        );

        if event_type == KeyEventType::Release && (term_mode.kitty_flags & KITTY_REPORT_EVENTS) == 0
        {
            return;
        }

        let mods = to_keymap_mods(self.modifiers);
        let is_named = matches!(event.logical_key, WinitKey::Named(_));
        let kitty_alt = (term_mode.kitty_flags & KITTY_DISAMBIGUATE) != 0
            && mods.alt
            && !is_printable_option_symbol(mods, event, term_mode.kitty_flags);
        let kitty_all = (term_mode.kitty_flags & KITTY_REPORT_ALL_KEYS) != 0;

        if mods.ctrl
            || mods.cmd
            || is_named
            || kitty_alt
            || kitty_all
            || event_type == KeyEventType::Release
        {
            let Some(mapped_key) = map_winit_key(&event.logical_key) else {
                return;
            };
            let opts = KeymapOptions {
                cmd_c_sends_sigint_without_selection: self
                    .config
                    .cmd_c_sends_sigint_without_selection,
                keymap_profile: self.config.keymap_profile,
            };

            match keymap::translate_key_event(
                mapped_key,
                mods,
                term_mode,
                has_selection,
                opts,
                event_type,
                event.text.as_deref(),
            ) {
                KeyAction::SendBytes(bytes) => {
                    if let Some(tab) = self.tabs.active_tab_mut() {
                        tab.scroll_to_bottom();
                        tab.clear_selection();
                        tab.send_bytes(bytes);
                    }
                    if self.tabs.clear_active_bell() {
                        self.request_redraw();
                    }
                }
                KeyAction::NewTab => self.spawn_new_tab(),
                KeyAction::SplitRight => self.split_active_tab(),
                KeyAction::FocusLeftPane => {
                    if self.tabs.focus_pane(PaneSide::Left) {
                        self.scroll_accum = 0.0;
                        self.sync_search_pane();
                        self.request_redraw();
                    }
                }
                KeyAction::FocusRightPane => {
                    if self.tabs.focus_pane(PaneSide::Right) {
                        self.scroll_accum = 0.0;
                        self.sync_search_pane();
                        self.request_redraw();
                    }
                }
                KeyAction::CloseTab => self.request_close_active(),
                KeyAction::NextTab => {
                    self.scroll_accum = 0.0;
                    self.tabs.next_tab();
                    self.sync_search_pane();
                    self.request_redraw();
                }
                KeyAction::PrevTab => {
                    self.scroll_accum = 0.0;
                    self.tabs.prev_tab();
                    self.sync_search_pane();
                    self.request_redraw();
                }
                KeyAction::SelectTab(idx) => {
                    self.scroll_accum = 0.0;
                    self.tabs.select_tab(idx);
                    self.sync_search_pane();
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
                KeyAction::OpenSearch => self.open_search(),
                KeyAction::HideWindow => self.hide_window(),
                KeyAction::FontSizeIncrease => self.adjust_font_size(1.0),
                KeyAction::FontSizeDecrease => self.adjust_font_size(-1.0),
                KeyAction::FontSizeReset => self.reset_font_size(),
                KeyAction::OpenSettings => self.toggle_settings(event_loop),
                KeyAction::None => {}
            }
            return;
        }

        if event.state == ElementState::Pressed
            && let Some(text) = &event.text
            && !text.is_empty()
            && let Some(tab) = self.tabs.active_tab_mut()
        {
            tab.scroll_to_bottom();
            tab.clear_selection();
            tab.send_bytes(text.as_bytes().to_vec());
            if self.tabs.clear_active_bell() {
                self.request_redraw();
            }
        }
    }

    fn handle_search_key_event(&mut self, event: &winit::event::KeyEvent) {
        let mods = to_keymap_mods(self.modifiers);
        let swapped = self.config.keymap_profile == KeymapProfile::LinuxSwapped;
        let logical_ctrl = if swapped { mods.cmd } else { mods.ctrl };

        if let Some(mapped_key) = map_winit_key(&event.logical_key) {
            match mapped_key {
                Key::Escape => {
                    self.close_search();
                    return;
                }
                Key::Enter | Key::F(3) => {
                    self.step_search(!mods.shift);
                    return;
                }
                Key::Up => {
                    self.step_search(true);
                    return;
                }
                Key::Down => {
                    self.step_search(false);
                    return;
                }
                Key::Backspace => {
                    if mods.cmd || mods.alt || logical_ctrl {
                        self.search.query.clear();
                    } else {
                        self.search.query.pop();
                    }
                    self.refresh_search(true);
                    return;
                }
                Key::Char('g' | 'G') if (mods.cmd || (swapped && logical_ctrl)) && !mods.alt => {
                    self.step_search(!mods.shift);
                    return;
                }
                Key::Char('f' | 'F')
                    if !mods.alt && ((mods.cmd && !mods.ctrl) || (logical_ctrl && mods.shift)) =>
                {
                    self.open_search();
                    return;
                }
                Key::Char('u' | 'U') if logical_ctrl && !mods.shift && !mods.alt => {
                    self.search.query.clear();
                    self.refresh_search(true);
                    return;
                }
                Key::Char('v' | 'V')
                    if !mods.alt && ((mods.cmd && !mods.ctrl) || (logical_ctrl && mods.shift)) =>
                {
                    #[cfg(target_os = "macos")]
                    if let Some(clip) = crate::platform::clipboard_get() {
                        let room = MAX_SEARCH_QUERY_CHARS
                            .saturating_sub(self.search.query.chars().count());
                        let cleaned: String = clip
                            .chars()
                            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                            .filter(|c| !c.is_control())
                            .take(room)
                            .collect();
                        if !cleaned.is_empty() {
                            self.search.query.push_str(&cleaned);
                            self.refresh_search(true);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }

        if !mods.ctrl
            && !mods.cmd
            && let Some(text) = &event.text
        {
            let mut changed = false;
            let mut len = self.search.query.chars().count();
            for ch in text.chars() {
                if len >= MAX_SEARCH_QUERY_CHARS {
                    break;
                }
                if !ch.is_control() {
                    self.search.query.push(ch);
                    len += 1;
                    changed = true;
                }
            }
            if changed {
                self.refresh_search(true);
            }
        }
    }

    pub(super) fn handle_ime_event(&mut self, ime: Ime) {
        match ime {
            Ime::Enabled => {}
            Ime::Preedit(text, _) => {
                if self.ime_preedit != text {
                    self.ime_preedit = text;
                    self.request_redraw();
                }
            }
            Ime::Commit(text) => {
                self.ime_preedit.clear();
                if text.is_empty() || self.pending_close.is_some() {
                    self.request_redraw();
                    return;
                }
                if self.search.active {
                    let mut changed = false;
                    let mut len = self.search.query.chars().count();
                    for ch in text.chars() {
                        if len >= MAX_SEARCH_QUERY_CHARS {
                            break;
                        }
                        if !ch.is_control() {
                            self.search.query.push(ch);
                            len += 1;
                            changed = true;
                        }
                    }
                    if changed {
                        self.refresh_search(true);
                    } else {
                        self.request_redraw();
                    }
                } else if let Some(tab) = self.tabs.active_tab_mut() {
                    tab.scroll_to_bottom();
                    tab.clear_selection();
                    tab.send_bytes(text.into_bytes());
                    self.tabs.clear_active_bell();
                    self.request_redraw();
                }
            }
            Ime::Disabled => {
                if !self.ime_preedit.is_empty() {
                    self.ime_preedit.clear();
                    self.request_redraw();
                }
            }
        }
    }

    fn handle_close_prompt_key_event(&mut self, event: &winit::event::KeyEvent) {
        let mods = to_keymap_mods(self.modifiers);
        if let Some(mapped_key) = map_winit_key(&event.logical_key) {
            if matches!(mapped_key, Key::Escape)
                || (!mods.ctrl
                    && !mods.cmd
                    && !mods.alt
                    && matches!(mapped_key, Key::Char('n' | 'N')))
            {
                self.cancel_pending_close();
                return;
            }
            if matches!(mapped_key, Key::Enter)
                || (!mods.ctrl
                    && !mods.cmd
                    && !mods.alt
                    && matches!(mapped_key, Key::Char('y' | 'Y')))
            {
                self.confirm_pending_close();
                return;
            }
            let opts = KeymapOptions {
                cmd_c_sends_sigint_without_selection: self
                    .config
                    .cmd_c_sends_sigint_without_selection,
                keymap_profile: self.config.keymap_profile,
            };
            if keymap::translate_key(mapped_key, mods, TermKeyMode::default(), false, opts)
                == KeyAction::CloseTab
            {
                self.confirm_pending_close();
            }
        }
    }
}

pub(super) fn to_keymap_mods(m: ModifiersState) -> Modifiers {
    Modifiers {
        ctrl: m.control_key(),
        alt: m.alt_key(),
        shift: m.shift_key(),
        cmd: m.super_key(),
    }
}

fn term_kitty_flags(m: TermMode) -> u8 {
    let mut flags = 0u8;
    if m.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        flags |= KITTY_DISAMBIGUATE;
    }
    if m.contains(TermMode::REPORT_EVENT_TYPES) {
        flags |= KITTY_REPORT_EVENTS;
    }
    if m.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        flags |= KITTY_REPORT_ALTERNATE;
    }
    if m.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        flags |= KITTY_REPORT_ALL_KEYS;
    }
    if m.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        flags |= KITTY_REPORT_TEXT;
    }
    flags
}

/// Preserves macOS Option-layer dead/symbol typing (e.g. Czech `@ # [ ] { } | \`) in Kitty mode.
fn is_printable_option_symbol(
    mods: Modifiers,
    event: &winit::event::KeyEvent,
    kitty_flags: u8,
) -> bool {
    if !mods.alt || mods.ctrl || mods.cmd || (kitty_flags & KITTY_REPORT_ALL_KEYS) != 0 {
        return false;
    }
    let Some(text) = event.text.as_deref() else {
        return false;
    };
    let mut chars = text.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return false;
    };
    !ch.is_control()
        && !ch.is_ascii_alphanumeric()
        && matches!(&event.logical_key, WinitKey::Character(s) if s.as_str() == text)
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

#[cfg(test)]
mod tests {
    use super::*;
    use global_hotkey::hotkey::HotKey;
    use std::str::FromStr;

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
}
