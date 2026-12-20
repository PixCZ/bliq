use std::time::{Duration, Instant};

use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, TouchPhase};
use winit::event_loop::ActiveEventLoop;
use winit::window::CursorIcon;

use crate::keymap::{self, MouseButton, MouseEventKind};
#[cfg(target_os = "macos")]
use crate::platform;
use crate::terminal::{PaneSide, PointerShape};

use super::QuakeApp;
use super::input::to_keymap_mods;
use super::render::{
    px_to_pane_cell, scrollbar_offset_for_thumb_y, scrollbar_thumb_rect, scrollbar_track,
};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(350);

impl QuakeApp {
    pub(super) fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        if !self.is_window_visible() || self.mouse_rescue_open {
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
        let (col, row, cell_side) = px_to_pane_cell(&hovered, cell_w, cell_h, px, py);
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
                let encoded =
                    keymap::encode_mouse_event(btn, MouseEventKind::Press, col, row, mods, sgr);
                let triggered = tab.record_mouse_event(&encoded, true);
                let mut bytes = Vec::with_capacity(encoded.len() * (steps as usize));
                for _ in 0..steps {
                    bytes.extend_from_slice(&encoded);
                }
                tab.send_bytes(bytes);
                if triggered {
                    self.check_stuck_mouse_prompt();
                }
            }
        } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            tab.send_bytes(keymap::encode_alt_scroll(
                lines,
                mode.contains(TermMode::APP_CURSOR),
            ));
        } else {
            tab.scroll_lines(lines);
            if self.dragging_selection && self.selection_pane == Some(hovered.side) {
                self.selection_dragged = true;
                tab.update_selection(col, row, cell_side);
            }
            self.update_hovered_link();
            self.request_redraw();
        }
    }

    pub(super) fn update_hovered_link(&mut self) {
        let mut next = None;
        let mut in_terminal = false;
        let mut mouse_reporting = false;
        let mut pane_cursor = None;

        if self.is_window_visible()
            && !self.dragging_selection
            && self.mouse_pressed_button.is_none()
        {
            let is_split = self.tabs.is_active_split();
            if let Some((layout, cell_w, cell_h, _)) = self.current_layout(is_split) {
                let [px, py] = self.cursor_px;
                in_terminal = py < layout.term_h;
                let over_ui = self.hit_rects.iter().any(|r| r.contains(px, py));
                let hovered = layout.hit_pane(px);
                let (col, row, _) = px_to_pane_cell(&hovered, cell_w, cell_h, px, py);
                let mods = to_keymap_mods(self.modifiers);
                if let Some(tab) = self.tabs.active_pane_mut(hovered.side) {
                    mouse_reporting = tab.mode().intersects(TermMode::MOUSE_MODE) && !mods.shift;
                    pane_cursor = tab.pointer_shape();
                    if self.modifiers.super_key()
                        && in_terminal
                        && !over_ui
                        && let Some(link) = tab.link_at(col, row)
                    {
                        next = Some((hovered.side, link));
                    }
                }
            }
        }

        if next != self.hovered_link {
            self.hovered_link = next;
            self.request_redraw();
        }

        if let Some(w) = &self.window {
            let [px, py] = self.cursor_px;
            let over_ui = self.hit_rects.iter().any(|r| r.contains(px, py));
            let icon = resolve_cursor_icon(
                in_terminal,
                over_ui,
                self.hovered_link.is_some(),
                self.modifiers.shift_key(),
                mouse_reporting,
                pane_cursor,
            );
            w.set_cursor(icon);
        }
    }

    pub(super) fn handle_cursor_moved(&mut self, x: f32, y: f32) {
        self.cursor_px = [x, y];
        if self.mouse_rescue_open {
            return;
        }
        let is_split = self.tabs.is_active_split();
        let Some((layout, cell_w, cell_h, _)) = self.current_layout(is_split) else {
            return;
        };
        let in_terminal = y < layout.term_h;
        let hovered = layout.hit_pane(x);
        let mods = to_keymap_mods(self.modifiers);

        if let Some((side, grab)) = self.scrollbar_drag {
            self.scroll_thumb_to(side, y - grab);
            return;
        }

        if self.dragging_selection {
            if self.hovered_link.take().is_some() {
                self.request_redraw();
            }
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
            if (self.selection_dragged || self.selection_anchor != Some((col, row, side)))
                && let Some(tab) = self.tabs.active_pane_mut(sel_side)
            {
                self.selection_dragged = true;
                tab.update_selection(col, row, side);
                self.request_redraw();
            }
            return;
        }

        self.update_hovered_link();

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

        if mouse_reporting {
            let sgr = mode.contains(TermMode::SGR_MOUSE);
            if let Some(held) = self.mouse_pressed_button {
                if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
                    && self.last_mouse_cell != Some((col, row))
                {
                    self.last_mouse_cell = Some((col, row));
                    let encoded =
                        keymap::encode_mouse_event(held, MouseEventKind::Drag, col, row, mods, sgr);
                    tab.record_mouse_event(&encoded, false);
                    tab.send_bytes(encoded);
                }
            } else if mode.contains(TermMode::MOUSE_MOTION)
                && in_terminal
                && self.last_mouse_cell != Some((col, row))
            {
                self.last_mouse_cell = Some((col, row));
                let encoded = keymap::encode_mouse_event(
                    MouseButton::None,
                    MouseEventKind::Move,
                    col,
                    row,
                    mods,
                    sgr,
                );
                tab.record_mouse_event(&encoded, false);
                tab.send_bytes(encoded);
            }
        }
    }

    /// Starts dragging the scrollbar when a press lands on its strip (visible only while scrolled
    /// up). Pressing the track off the thumb centres the thumb on the cursor first.
    fn begin_scrollbar_drag(&mut self, px: f32, py: f32) -> bool {
        let Some((layout, _, _, scale)) = self.current_layout(self.tabs.is_active_split()) else {
            return false;
        };
        if py >= layout.term_h {
            return false;
        }
        let side = layout.hit_pane(px).side;
        let pane = layout.pane_rect_for(side);
        let (bar_x, bar_w, track_y, track_h) = scrollbar_track(&pane, layout.term_h, scale);
        // Wider than the painted 4px bar so it is easy to grab.
        let grab_w = bar_w + (8.0 * scale).round();
        if px < bar_x + bar_w - grab_w || px > pane.outer_x + pane.outer_w {
            return false;
        }
        let Some(tab) = self.tabs.active_pane_mut(side) else {
            return false;
        };
        let (total_history, offset) = tab.scroll_metrics();
        let Some((thumb_y, thumb_h)) = scrollbar_thumb_rect(
            track_y,
            track_h,
            scale,
            usize::from(pane.rows),
            total_history,
            offset,
        ) else {
            return false;
        };
        let grab = if py >= thumb_y && py <= thumb_y + thumb_h {
            py - thumb_y
        } else {
            thumb_h / 2.0
        };
        self.scrollbar_drag = Some((side, grab));
        self.scroll_thumb_to(side, py - grab);
        true
    }

    fn scroll_thumb_to(&mut self, side: PaneSide, thumb_y: f32) {
        let Some((layout, _, _, scale)) = self.current_layout(self.tabs.is_active_split()) else {
            return;
        };
        let pane = layout.pane_rect_for(side);
        let (_, _, track_y, track_h) = scrollbar_track(&pane, layout.term_h, scale);
        let Some(tab) = self.tabs.active_pane_mut(side) else {
            return;
        };
        let (total_history, offset) = tab.scroll_metrics();
        let target = scrollbar_offset_for_thumb_y(
            thumb_y,
            track_y,
            track_h,
            scale,
            usize::from(pane.rows),
            total_history,
        );
        let delta = target as i64 - offset as i64;
        if delta != 0 {
            tab.scroll_lines(delta.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
            self.request_redraw();
        }
    }

    /// Shows the right-click menu with labels matching the current tab and window state.
    pub(super) fn open_context_menu(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(ctx) = &self.context_menu {
            let is_split = self.tabs.is_active_split();
            ctx.split.set_enabled(!is_split);
            ctx.close
                .set_text(if is_split { "Close Pane" } else { "Close Tab" });
            ctx.window_mode.set_text(if platform::is_windowed() {
                "Show as Drop-Down"
            } else {
                "Show as Window"
            });
            self.in_context_menu = true;
            platform::show_context_menu(&ctx.menu);
            self.in_context_menu = false;
        }
    }

    pub(super) fn handle_mouse_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: ElementState,
        button: WinitMouseButton,
    ) {
        if self.mouse_rescue_open {
            return;
        }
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

        if button == WinitMouseButton::Left {
            match state {
                ElementState::Released if self.scrollbar_drag.take().is_some() => return,
                ElementState::Pressed if self.begin_scrollbar_drag(px, py) => return,
                _ => {}
            }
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

        // Clicking into the terminal hands the keyboard back to it; other buttons over the search
        // bar stay with the bar instead of reaching the pane underneath.
        if state == ElementState::Pressed && in_terminal && self.search.active {
            if self.hit_rects.iter().any(|r| r.contains(px, py)) {
                return;
            }
            self.close_search();
        }

        let hovered = layout.hit_pane(px);
        if state == ElementState::Pressed && in_terminal && self.tabs.focus_pane(hovered.side) {
            self.scroll_accum = 0.0;
            self.click_streak = 0;
            self.last_click_cell = None;
            self.request_redraw();
        }

        if state == ElementState::Pressed
            && button == WinitMouseButton::Left
            && in_terminal
            && self.modifiers.super_key()
        {
            let pane = layout.pane_rect_for(hovered.side);
            let (col, row, _) = px_to_pane_cell(&pane, cell_w, cell_h, px, py);
            if let Some(tab) = self.tabs.active_pane_mut(hovered.side)
                && let Some(link) = tab.link_at(col, row)
            {
                #[cfg(target_os = "macos")]
                platform::open_url(&link.uri);
                #[cfg(not(target_os = "macos"))]
                let _ = link;
                return;
            }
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
            let mut triggered = false;
            match state {
                ElementState::Pressed if in_terminal => {
                    self.mouse_pressed_button = Some(mapped_btn);
                    self.mouse_pressed_pane = Some(target_side);
                    self.last_mouse_cell = Some((col, row));
                    let encoded = keymap::encode_mouse_event(
                        mapped_btn,
                        MouseEventKind::Press,
                        col,
                        row,
                        mods,
                        sgr,
                    );
                    triggered = tab.record_mouse_event(&encoded, true);
                    tab.send_bytes(encoded);
                }
                ElementState::Released => {
                    if self.mouse_pressed_button == Some(mapped_btn) {
                        self.mouse_pressed_button = None;
                        self.mouse_pressed_pane = None;
                    }
                    self.last_mouse_cell = Some((col, row));
                    let encoded = keymap::encode_mouse_event(
                        mapped_btn,
                        MouseEventKind::Release,
                        col,
                        row,
                        mods,
                        sgr,
                    );
                    triggered = tab.record_mouse_event(&encoded, true);
                    tab.send_bytes(encoded);
                }
                ElementState::Pressed => {}
            }
            if triggered {
                self.check_stuck_mouse_prompt();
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
}

fn pointer_shape_to_cursor_icon(shape: PointerShape) -> CursorIcon {
    match shape {
        PointerShape::Default => CursorIcon::Default,
        PointerShape::ContextMenu => CursorIcon::ContextMenu,
        PointerShape::Help => CursorIcon::Help,
        PointerShape::Pointer => CursorIcon::Pointer,
        PointerShape::Progress => CursorIcon::Progress,
        PointerShape::Wait => CursorIcon::Wait,
        PointerShape::Cell => CursorIcon::Cell,
        PointerShape::Crosshair => CursorIcon::Crosshair,
        PointerShape::Text => CursorIcon::Text,
        PointerShape::VerticalText => CursorIcon::VerticalText,
        PointerShape::Alias => CursorIcon::Alias,
        PointerShape::Copy => CursorIcon::Copy,
        PointerShape::Move => CursorIcon::Move,
        PointerShape::NoDrop => CursorIcon::NoDrop,
        PointerShape::NotAllowed => CursorIcon::NotAllowed,
        PointerShape::Grab => CursorIcon::Grab,
        PointerShape::Grabbing => CursorIcon::Grabbing,
        PointerShape::EResize => CursorIcon::EResize,
        PointerShape::NResize => CursorIcon::NResize,
        PointerShape::NeResize => CursorIcon::NeResize,
        PointerShape::NwResize => CursorIcon::NwResize,
        PointerShape::SResize => CursorIcon::SResize,
        PointerShape::SeResize => CursorIcon::SeResize,
        PointerShape::SwResize => CursorIcon::SwResize,
        PointerShape::WResize => CursorIcon::WResize,
        PointerShape::EwResize => CursorIcon::EwResize,
        PointerShape::NsResize => CursorIcon::NsResize,
        PointerShape::NeswResize => CursorIcon::NeswResize,
        PointerShape::NwseResize => CursorIcon::NwseResize,
        PointerShape::ColResize => CursorIcon::ColResize,
        PointerShape::RowResize => CursorIcon::RowResize,
        PointerShape::AllScroll => CursorIcon::AllScroll,
        PointerShape::ZoomIn => CursorIcon::ZoomIn,
        PointerShape::ZoomOut => CursorIcon::ZoomOut,
    }
}

fn resolve_cursor_icon(
    in_terminal: bool,
    over_ui: bool,
    has_hovered_link: bool,
    shift_held: bool,
    mouse_reporting: bool,
    pane_cursor: Option<PointerShape>,
) -> CursorIcon {
    if has_hovered_link || (in_terminal && over_ui) {
        CursorIcon::Pointer
    } else if !in_terminal {
        CursorIcon::Default
    } else if shift_held {
        CursorIcon::Text
    } else if let Some(shape) = pane_cursor {
        pointer_shape_to_cursor_icon(shape)
    } else if mouse_reporting {
        CursorIcon::Default
    } else {
        CursorIcon::Text
    }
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

pub(super) fn resolve_middle_click_paste(
    primary: Option<&(String, isize)>,
    current_change_count: isize,
) -> Option<&str> {
    primary
        .filter(|(_, saved_count)| *saved_count == current_change_count)
        .map(|(text, _)| text.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn mouse_reporting_keeps_active_drag_and_press_consistent() {
        assert!(should_report_mouse_input(true, false, true, false, false));
        assert!(!should_report_mouse_input(true, true, true, false, false));
        // Releasing Shift before releasing mouse button during Shift+drag still completes selection.
        assert!(!should_report_mouse_input(true, false, false, true, false));
        // Pressing Shift mid-drag in a TUI still delivers the matching release event to the TUI.
        assert!(should_report_mouse_input(true, true, false, false, true));
    }

    #[test]
    fn cursor_icon_respects_osc22_links_and_shift_override() {
        // Hovered link and overlay UI always win.
        assert_eq!(
            resolve_cursor_icon(true, false, true, false, true, Some(PointerShape::Wait)),
            CursorIcon::Pointer
        );
        assert_eq!(
            resolve_cursor_icon(true, true, false, false, false, Some(PointerShape::Text)),
            CursorIcon::Pointer
        );
        // Outside terminal area (tab bar) stays Default even with OSC 22 active.
        assert_eq!(
            resolve_cursor_icon(false, false, false, false, false, Some(PointerShape::Wait)),
            CursorIcon::Default
        );
        // Holding Shift forces text-selection I-beam over OSC 22 & mouse reporting.
        assert_eq!(
            resolve_cursor_icon(
                true,
                false,
                false,
                true,
                true,
                Some(PointerShape::ColResize)
            ),
            CursorIcon::Text
        );
        // Otherwise OSC 22 shape is applied.
        assert_eq!(
            resolve_cursor_icon(
                true,
                false,
                false,
                false,
                true,
                Some(PointerShape::ColResize)
            ),
            CursorIcon::ColResize
        );
        // Fallback without OSC 22: Default when mouse reporting, Text otherwise.
        assert_eq!(
            resolve_cursor_icon(true, false, false, false, true, None),
            CursorIcon::Default
        );
        assert_eq!(
            resolve_cursor_icon(true, false, false, false, false, None),
            CursorIcon::Text
        );
    }
}
