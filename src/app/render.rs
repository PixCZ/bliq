use alacritty_terminal::index::Side;
use alacritty_terminal::vte::ansi::CursorShape;
use unicode_width::UnicodeWidthChar;
use winit::dpi::{PhysicalPosition, PhysicalSize};

use crate::config::ColorPalette;
use crate::glyphs::{CellMetrics, GlyphKey};
use crate::gpu::{GpuState, QuadInstance};
use crate::scrollback::{CellStyle, RgbColor, StoredColor, UnderlineStyle};
use crate::terminal::{PaneSide, SearchMatch, TabProgress, TerminalSnapshot};

use super::{HitRect, PaneRect, PendingClose, QuakeApp, UiAction, ViewportLayout};

const BTN_ACTIVE_BG: [f32; 4] = [76.0 / 255.0, 86.0 / 255.0, 106.0 / 255.0, 1.0];
const TEXT_MUTED: [f32; 4] = [165.0 / 255.0, 173.0 / 255.0, 186.0 / 255.0, 1.0];
const SEARCH_MATCH_BG: [f32; 4] = [1.0, 0.82, 0.25, 0.28];
const SEARCH_CURRENT_BG: [f32; 4] = [1.0, 0.58, 0.12, 0.50];
const SEARCH_NO_MATCH_FG: [f32; 4] = [0.95, 0.45, 0.45, 1.0];
const CLOSE_PROMPT_ACCENT: [f32; 4] = [0.90, 0.35, 0.30, 0.95];
const CLOSE_DANGER_BTN_BG: [f32; 4] = [0.72, 0.24, 0.22, 1.0];

#[derive(Default)]
struct PaneOverlays<'a> {
    search: Option<(&'a [SearchMatch], usize)>,
    hovered_link: Option<&'a [(usize, usize, usize)]>,
    ime_preedit: Option<&'a str>,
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

impl QuakeApp {
    pub(super) fn render_frame(&mut self) {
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
        let active_search = self
            .search
            .active
            .then_some((self.search.matches.as_slice(), self.search.current));
        let link_spans_for = |side: PaneSide| {
            self.hovered_link
                .as_ref()
                .filter(|(link_side, _)| *link_side == side)
                .map(|(_, link)| link.spans.as_slice())
        };
        let active_preedit = (!self.search.active && !self.ime_preedit.is_empty())
            .then_some(self.ime_preedit.as_str());
        let terminal_focused = !self.search.active && self.pending_close.is_none();
        let left_overlays = PaneOverlays {
            search: active_search.filter(|_| focused_side == PaneSide::Left),
            hovered_link: link_spans_for(PaneSide::Left),
            ime_preedit: active_preedit.filter(|_| focused_side == PaneSide::Left),
        };
        if let Some(pill) = render_pane(
            &mut self.instances,
            gpu,
            &left_snap,
            layout.left,
            terminal_focused && focused_side == PaneSide::Left,
            &theme,
            left_overlays,
        ) {
            self.hit_rects.push(pill);
        }
        if let (Some(rsnap), Some(rrect)) = (right_snap.as_ref(), layout.right) {
            let right_overlays = PaneOverlays {
                search: active_search.filter(|_| focused_side == PaneSide::Right),
                hovered_link: link_spans_for(PaneSide::Right),
                ime_preedit: active_preedit.filter(|_| focused_side == PaneSide::Right),
            };
            if let Some(pill) = render_pane(
                &mut self.instances,
                gpu,
                rsnap,
                rrect,
                terminal_focused && focused_side == PaneSide::Right,
                &theme,
                right_overlays,
            ) {
                self.hit_rects.push(pill);
            }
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

        let ime_area = if self.search.active {
            Some(render_search_bar(
                &mut self.instances,
                &mut self.hit_rects,
                gpu,
                &self.search,
                &self.ime_preedit,
                surf_w as f32,
                scale,
                cell_w,
                cell_h,
                pal,
                fg_default,
            ))
        } else {
            let focused_snap = if focused_side == PaneSide::Left {
                &left_snap
            } else {
                right_snap.as_ref().unwrap_or(&left_snap)
            };
            let focused_rect = layout.pane_rect_for(focused_side);
            focused_snap.cursor.map(|c| {
                (
                    [
                        (focused_rect.x + (c.col as f32) * cell_w).round() as i32,
                        (focused_rect.y + (c.row as f32) * cell_h).round() as i32,
                    ],
                    [
                        cell_w.round().max(1.0) as u32,
                        cell_h.round().max(1.0) as u32,
                    ],
                )
            })
        };

        if ime_area != self.last_ime_cursor_area {
            self.last_ime_cursor_area = ime_area;
            if let (Some((pos, size)), Some(w)) = (ime_area, &self.window) {
                w.set_ime_cursor_area(
                    PhysicalPosition::new(pos[0], pos[1]),
                    PhysicalSize::new(size[0], size[1]),
                );
            }
        }

        if let Some(pending) = &self.pending_close {
            render_close_prompt(
                &mut self.instances,
                &mut self.hit_rects,
                gpu,
                pending,
                surf_w as f32,
                scale,
                cell_w,
                cell_h,
                pal,
                fg_default,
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
            let bell_extra = if summary.has_bell { cell_w * 2.5 } else { 0.0 };
            let close_extra = if summaries.len() > 1 {
                cell_w * 2.0
            } else {
                0.0
            };
            let tab_w = (label.chars().count() as f32) * cell_w
                + btn_pad_x * 2.0
                + bell_extra
                + close_extra;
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
            if summary.progress != TabProgress::None {
                let prog_h = (2.5 * scale).round().max(2.0);
                let prog_y = btn_y + btn_h - prog_h;
                GpuState::push_rect(
                    &mut self.instances,
                    cursor_x,
                    prog_y,
                    tab_w,
                    prog_h,
                    [1.0, 1.0, 1.0, 0.10],
                );
                match summary.progress {
                    TabProgress::None => {}
                    TabProgress::Normal(pct) => {
                        let w = tab_w * (f32::from(pct) / 100.0);
                        if w > 0.0 {
                            GpuState::push_rect(
                                &mut self.instances,
                                cursor_x,
                                prog_y,
                                w,
                                prog_h,
                                triple_rgba(pal.selection_bg, 0.95),
                            );
                        }
                    }
                    TabProgress::Error(pct) => {
                        let w = tab_w * (f32::from(pct) / 100.0);
                        if w > 0.0 {
                            GpuState::push_rect(
                                &mut self.instances,
                                cursor_x,
                                prog_y,
                                w,
                                prog_h,
                                [0.90, 0.30, 0.28, 0.95],
                            );
                        }
                    }
                    TabProgress::Paused(pct) => {
                        let w = tab_w * (f32::from(pct) / 100.0);
                        if w > 0.0 {
                            GpuState::push_rect(
                                &mut self.instances,
                                cursor_x,
                                prog_y,
                                w,
                                prog_h,
                                [0.95, 0.72, 0.20, 0.95],
                            );
                        }
                    }
                    TabProgress::Indeterminate => {
                        let seg_w = (tab_w * 0.30).max(8.0 * scale).min(tab_w);
                        let t = (self.started_at.elapsed().as_secs_f32() * 0.85).fract();
                        let pos = if t < 0.5 { t * 2.0 } else { (1.0 - t) * 2.0 };
                        let seg_x = cursor_x + (tab_w - seg_w) * pos;
                        GpuState::push_rect(
                            &mut self.instances,
                            seg_x,
                            prog_y,
                            seg_w,
                            prog_h,
                            triple_rgba(pal.selection_bg, 0.90),
                        );
                    }
                }
            }
            let label_end_x = gpu.push_text(
                &mut self.instances,
                &label,
                [cursor_x + btn_pad_x, text_y],
                summary.is_active,
                false,
                text_col,
            );
            if summary.has_bell {
                gpu.push_glyph(
                    &mut self.instances,
                    GlyphKey {
                        ch: '🔔',
                        bold: false,
                        italic: false,
                    },
                    label_end_x + cell_w * 0.5,
                    text_y,
                    fg_default,
                );
            }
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

/// `is_focused` is false for the inactive split pane and while the search or close-prompt bar owns
/// keyboard input, so the cursor dims to a hollow block whenever typing would not reach this pane.
fn render_pane(
    instances: &mut Vec<QuadInstance>,
    gpu: &mut GpuState,
    snapshot: &TerminalSnapshot,
    pane: PaneRect,
    is_focused: bool,
    theme: &PaneRenderTheme,
    overlays: PaneOverlays<'_>,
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

            if visible_cols > 0 && (run.style.underline.is_some() || run.style.strikeout) {
                let lx = pane.x + (run_start_col as f32) * theme.cell_w;
                let lw = (visible_cols as f32) * theme.cell_w;
                let thick = theme.scale.max(1.0);
                if run.style.underline.is_some() {
                    let ul_color = run
                        .style
                        .underline_color
                        .resolve(theme.palette)
                        .map_or(fg, |c| rgb_to_rgba(c, fg[3]));
                    push_underline(
                        instances,
                        run.style.underline,
                        lx,
                        row_y,
                        lw,
                        theme,
                        ul_color,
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

    if let Some((matches, current_idx)) = overlays.search
        && !matches.is_empty()
    {
        let start_global = snapshot
            .cold_lines
            .saturating_add(snapshot.hot_lines)
            .saturating_sub(snapshot.scroll_offset);
        let end_global = start_global.saturating_add(max_rows);
        let first = matches.partition_point(|m| m.global_line >= end_global);
        let last = matches.partition_point(|m| m.global_line >= start_global);
        if let Some(visible) = matches.get(first..last) {
            for (offset_idx, m) in visible.iter().enumerate() {
                let row_idx = m.global_line - start_global;
                if row_idx >= max_rows || m.start_col >= max_cols {
                    continue;
                }
                let end_col = m.end_col.min(max_cols);
                if end_col <= m.start_col {
                    continue;
                }
                let color = if first + offset_idx == current_idx {
                    SEARCH_CURRENT_BG
                } else {
                    SEARCH_MATCH_BG
                };
                let mx = pane.x + (m.start_col as f32) * theme.cell_w;
                let my = pane.y + (row_idx as f32) * theme.cell_h;
                let mw = ((end_col - m.start_col) as f32) * theme.cell_w;
                GpuState::push_rect(instances, mx, my, mw, theme.cell_h, color);
            }
        }
    }

    if let Some(spans) = overlays.hovered_link {
        let thick = theme.scale.max(1.0);
        let link_col = triple_rgba(theme.palette.selection_bg, 0.95);
        for &(row_idx, start_col, end_col) in spans {
            if row_idx >= max_rows || start_col >= max_cols {
                continue;
            }
            let clamped_end = end_col.min(max_cols);
            if clamped_end <= start_col {
                continue;
            }
            let lx = pane.x + (start_col as f32) * theme.cell_w;
            let ly = pane.y + (row_idx as f32) * theme.cell_h + theme.cell_h - thick - 1.0;
            let lw = ((clamped_end - start_col) as f32) * theme.cell_w;
            GpuState::push_rect(instances, lx, ly, lw, thick, link_col);
        }
    }

    if let Some(preedit) = overlays.ime_preedit
        && let Some(cursor) = snapshot.cursor
        && cursor.row < max_rows
    {
        let start_col = cursor.col.min(max_cols.saturating_sub(1));
        let row_y = pane.y + (cursor.row as f32) * theme.cell_h;
        let preedit_cols: usize = preedit
            .chars()
            .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(1).max(1))
            .sum();
        let vis_cols = preedit_cols.min(max_cols.saturating_sub(start_col));
        if vis_cols > 0 {
            let bx = pane.x + (start_col as f32) * theme.cell_w;
            let bw = (vis_cols as f32) * theme.cell_w;
            GpuState::push_rect(
                instances,
                bx,
                row_y,
                bw,
                theme.cell_h,
                triple_rgba(theme.palette.tab_active_bg, 0.96),
            );
            let mut c_col = start_col;
            for ch in preedit.chars() {
                let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
                if c_col + w > max_cols {
                    break;
                }
                if ch != ' ' {
                    let gx = pane.x + (c_col as f32) * theme.cell_w;
                    gpu.push_glyph(
                        instances,
                        GlyphKey {
                            ch,
                            bold: false,
                            italic: false,
                        },
                        gx,
                        row_y,
                        theme.fg_default,
                    );
                }
                c_col = c_col.saturating_add(w);
            }
            let thick = theme.scale.max(1.0);
            GpuState::push_rect(
                instances,
                bx,
                row_y + theme.cell_h - thick - 1.0,
                ((c_col - start_col) as f32) * theme.cell_w,
                thick,
                theme.cursor_color,
            );
        }
    }

    if let Some(cursor) = snapshot.cursor
        && cursor.col < max_cols
        && cursor.row < max_rows
        && cursor.shape != CursorShape::Hidden
    {
        let cx = pane.x + (cursor.col as f32) * theme.cell_w;
        let cy = pane.y + (cursor.row as f32) * theme.cell_h;
        if snapshot.password_input {
            let alpha = if is_focused { 1.0 } else { 0.55 };
            gpu.push_glyph(
                instances,
                GlyphKey {
                    ch: '🔒',
                    bold: false,
                    italic: false,
                },
                cx,
                cy,
                [1.0, 1.0, 1.0, alpha],
            );
        } else {
            let (shape, color) = if !is_focused {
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
    }

    if snapshot.scroll_offset == 0 {
        return None;
    }

    let (bar_x, bar_w, track_y, track_h) = scrollbar_track(&pane, theme.term_h, theme.scale);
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

#[expect(
    clippy::too_many_arguments,
    reason = "search overlay draws into shared GPU buffers from frame layout metrics"
)]
fn render_search_bar(
    instances: &mut Vec<QuadInstance>,
    hit_rects: &mut Vec<HitRect>,
    gpu: &mut GpuState,
    search: &super::SearchState,
    ime_preedit: &str,
    surf_w: f32,
    scale: f32,
    cell_w: f32,
    cell_h: f32,
    pal: &ColorPalette,
    fg_default: [f32; 4],
) -> ([i32; 2], [u32; 2]) {
    let pad_x = (8.0 * scale).round();
    let pad_y = (5.0 * scale).round();
    let gap = (6.0 * scale).round();
    let inner_pad_x = (6.0 * scale).round();
    let inner_h = cell_h + (6.0 * scale).round();
    let bar_h = inner_h + pad_y * 2.0;
    let btn_w = cell_w + (10.0 * scale).round();

    let counter = if search.query.is_empty() {
        String::new()
    } else if search.matches.is_empty() {
        "0/0".to_owned()
    } else {
        let plus = if search.truncated { "+" } else { "" };
        format!("{}/{}{}", search.current + 1, search.matches.len(), plus)
    };
    let counter_w = if counter.is_empty() {
        0.0
    } else {
        (counter.chars().count() as f32) * cell_w + gap
    };

    let fixed_w = pad_x * 2.0 + counter_w + gap * 3.0 + btn_w * 3.0;
    let input_w = (24.0 * cell_w).min((surf_w - fixed_w - (24.0 * scale)).max(8.0 * cell_w));
    let bar_w = fixed_w + input_w;
    let bar_x = (surf_w - (10.0 * scale).round() - bar_w).max((8.0 * scale).round());
    let bar_y = (8.0 * scale).round();

    hit_rects.push(HitRect {
        x: bar_x,
        y: bar_y,
        w: bar_w,
        h: bar_h,
        action: UiAction::SearchNoop,
    });

    GpuState::push_rect(
        instances,
        bar_x,
        bar_y,
        bar_w,
        bar_h,
        triple_rgba(pal.tab_active_bg, 0.96),
    );
    // A full accent frame marks the bar as the keyboard focus, not just a passive overlay.
    let border = scale.round().max(1.0);
    let focus = triple_rgba(pal.selection_bg, 0.90);
    GpuState::push_rect(instances, bar_x, bar_y, bar_w, border * 2.0, focus);
    GpuState::push_rect(
        instances,
        bar_x,
        bar_y + bar_h - border,
        bar_w,
        border,
        focus,
    );
    GpuState::push_rect(instances, bar_x, bar_y, border, bar_h, focus);
    GpuState::push_rect(
        instances,
        bar_x + bar_w - border,
        bar_y,
        border,
        bar_h,
        focus,
    );

    let inner_y = bar_y + pad_y;
    let text_y = inner_y + ((inner_h - cell_h) * 0.5).floor();
    let input_x = bar_x + pad_x;
    let outline = triple_rgba(pal.selection_bg, 0.70);
    GpuState::push_rect(
        instances,
        input_x - border,
        inner_y - border,
        input_w + border * 2.0,
        inner_h + border * 2.0,
        outline,
    );
    GpuState::push_rect(
        instances,
        input_x,
        inner_y,
        input_w,
        inner_h,
        triple_rgba(pal.tab_bar_bg, 1.0),
    );

    let max_chars = ((input_w - inner_pad_x * 2.0) / cell_w).floor().max(1.0) as usize;
    let query_chars = search.query.chars().count();
    let preedit_chars = ime_preedit.chars().count();
    let total_chars = query_chars + preedit_chars;
    let caret_x = if total_chars == 0 {
        gpu.push_text(
            instances,
            "Find…",
            [input_x + inner_pad_x, text_y],
            false,
            false,
            TEXT_MUTED,
        );
        input_x + inner_pad_x
    } else {
        let skip = total_chars.saturating_sub(max_chars);
        let visible_query: String = search.query.chars().skip(skip).collect();
        let vis_q_len = visible_query.chars().count();
        let q_start_x = input_x + inner_pad_x;
        if !visible_query.is_empty() {
            gpu.push_text(
                instances,
                &visible_query,
                [q_start_x, text_y],
                false,
                false,
                fg_default,
            );
        }
        let q_end_x = q_start_x + (vis_q_len as f32) * cell_w;
        let pre_skip = skip.saturating_sub(query_chars);
        let visible_preedit: String = ime_preedit.chars().skip(pre_skip).collect();
        let vis_pre_len = visible_preedit.chars().count();
        if !visible_preedit.is_empty() {
            gpu.push_text(
                instances,
                &visible_preedit,
                [q_end_x, text_y],
                false,
                false,
                fg_default,
            );
            let thick = scale.max(1.0);
            GpuState::push_rect(
                instances,
                q_end_x,
                text_y + cell_h - thick - 1.0,
                (vis_pre_len as f32) * cell_w,
                thick,
                triple_rgba(pal.cursor, 0.9),
            );
        }
        q_end_x + (vis_pre_len as f32) * cell_w
    };
    let caret_w = (2.0 * scale).round().max(1.0);
    let caret_clamped_x = caret_x.min(input_x + input_w - inner_pad_x);
    let caret_y = inner_y + (3.0 * scale).round();
    let caret_h = (inner_h - 6.0 * scale).max(cell_h);
    GpuState::push_rect(
        instances,
        caret_clamped_x,
        caret_y,
        caret_w,
        caret_h,
        triple_rgba(pal.cursor, 1.0),
    );

    let mut cx = input_x + input_w + gap;
    if !counter.is_empty() {
        let counter_color = if search.matches.is_empty() {
            SEARCH_NO_MATCH_FG
        } else {
            TEXT_MUTED
        };
        gpu.push_text(
            instances,
            &counter,
            [cx, text_y],
            false,
            false,
            counter_color,
        );
        cx += counter_w;
    }

    let buttons = [
        ("↑", UiAction::SearchOlder),
        ("↓", UiAction::SearchNewer),
        ("×", UiAction::CloseSearch),
    ];
    let btn_bg = triple_rgba(pal.tab_inactive_bg, 1.0);
    for (label, action) in buttons {
        GpuState::push_rect(instances, cx, inner_y, btn_w, inner_h, btn_bg);
        gpu.push_text(
            instances,
            label,
            [cx + ((btn_w - cell_w) * 0.5).floor(), text_y],
            false,
            false,
            fg_default,
        );
        hit_rects.push(HitRect {
            x: cx,
            y: inner_y,
            w: btn_w,
            h: inner_h,
            action,
        });
        cx += btn_w + gap;
    }

    (
        [caret_clamped_x.round() as i32, caret_y.round() as i32],
        [
            cell_w.round().max(1.0) as u32,
            caret_h.round().max(1.0) as u32,
        ],
    )
}

fn format_close_prompt(is_pane: bool, process: &str) -> String {
    let target = if is_pane { "pane" } else { "tab" };
    format!(
        "Close {target} running \"{}\"?",
        truncate_title(process, 24)
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "close confirmation overlay draws into shared GPU buffers from frame layout metrics"
)]
fn render_close_prompt(
    instances: &mut Vec<QuadInstance>,
    hit_rects: &mut Vec<HitRect>,
    gpu: &mut GpuState,
    pending: &PendingClose,
    surf_w: f32,
    scale: f32,
    cell_w: f32,
    cell_h: f32,
    pal: &ColorPalette,
    fg_default: [f32; 4],
) {
    let msg = format_close_prompt(pending.is_pane, &pending.process);
    let close_label = "Close";
    let cancel_label = "Cancel";
    let pad_x = (12.0 * scale).round();
    let pad_y = (6.0 * scale).round();
    let gap = (8.0 * scale).round();
    let btn_pad_x = (10.0 * scale).round();
    let inner_h = cell_h + (6.0 * scale).round();
    let bar_h = inner_h + pad_y * 2.0;

    let msg_w = (msg.chars().count() as f32) * cell_w;
    let close_w = (close_label.chars().count() as f32) * cell_w + btn_pad_x * 2.0;
    let cancel_w = (cancel_label.chars().count() as f32) * cell_w + btn_pad_x * 2.0;
    let bar_w = pad_x * 2.0 + msg_w + gap * 2.0 + close_w + cancel_w;
    let bar_x = ((surf_w - bar_w) * 0.5).round().max((8.0 * scale).round());
    let bar_y = (8.0 * scale).round();

    hit_rects.push(HitRect {
        x: bar_x,
        y: bar_y,
        w: bar_w,
        h: bar_h,
        action: UiAction::ClosePromptNoop,
    });

    GpuState::push_rect(
        instances,
        bar_x,
        bar_y,
        bar_w,
        bar_h,
        triple_rgba(pal.tab_active_bg, 0.97),
    );
    let accent_h = (2.0 * scale).round().max(1.0);
    GpuState::push_rect(
        instances,
        bar_x,
        bar_y,
        bar_w,
        accent_h,
        CLOSE_PROMPT_ACCENT,
    );

    let inner_y = bar_y + pad_y;
    let text_y = inner_y + ((inner_h - cell_h) * 0.5).floor();
    let mut cx = bar_x + pad_x;
    gpu.push_text(instances, &msg, [cx, text_y], false, false, fg_default);
    cx += msg_w + gap;

    GpuState::push_rect(
        instances,
        cx,
        inner_y,
        close_w,
        inner_h,
        CLOSE_DANGER_BTN_BG,
    );
    gpu.push_text(
        instances,
        close_label,
        [cx + btn_pad_x, text_y],
        true,
        false,
        [1.0, 1.0, 1.0, 1.0],
    );
    hit_rects.push(HitRect {
        x: cx,
        y: inner_y,
        w: close_w,
        h: inner_h,
        action: UiAction::ConfirmClose,
    });
    cx += close_w + gap;

    GpuState::push_rect(
        instances,
        cx,
        inner_y,
        cancel_w,
        inner_h,
        triple_rgba(pal.tab_inactive_bg, 1.0),
    );
    gpu.push_text(
        instances,
        cancel_label,
        [cx + btn_pad_x, text_y],
        false,
        false,
        fg_default,
    );
    hit_rects.push(HitRect {
        x: cx,
        y: inner_y,
        w: cancel_w,
        h: inner_h,
        action: UiAction::CancelClose,
    });
}

/// Scrollbar geometry shared by painting and mouse dragging: `(x, width, track_y, track_h)`.
pub(super) fn scrollbar_track(pane: &PaneRect, term_h: f32, scale: f32) -> (f32, f32, f32, f32) {
    let bar_w = (4.0 * scale).round().max(2.0);
    let bar_margin = (2.0 * scale).round().max(1.0);
    let bar_x = pane.outer_x + pane.outer_w - bar_w - bar_margin;
    (bar_x, bar_w, pane.y, (term_h - pane.y * 2.0).max(0.0))
}

fn scrollbar_thumb_h(track_h: f32, scale: f32, rows: usize, total_history: usize) -> f32 {
    let total_lines = (total_history + rows).max(1) as f32;
    let visible_ratio = (rows as f32 / total_lines).clamp(0.0, 1.0);
    let min_thumb_h = (24.0 * scale).min(track_h);
    (track_h * visible_ratio).max(min_thumb_h).min(track_h)
}

/// Scroll offset for a thumb whose top edge is at `thumb_y`; inverse of `scrollbar_thumb_rect`.
pub(super) fn scrollbar_offset_for_thumb_y(
    thumb_y: f32,
    track_y: f32,
    track_h: f32,
    scale: f32,
    rows: usize,
    total_history: usize,
) -> usize {
    let max_travel = (track_h - scrollbar_thumb_h(track_h, scale, rows, total_history)).max(0.0);
    if max_travel <= 0.0 {
        return 0;
    }
    let frac_from_top = ((thumb_y - track_y) / max_travel).clamp(0.0, 1.0);
    ((1.0 - frac_from_top) * total_history as f32).round() as usize
}

pub(super) fn scrollbar_thumb_rect(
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
    let thumb_h = scrollbar_thumb_h(track_h, scale, rows, total_history);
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

pub(super) fn compute_viewport_layout(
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

pub(super) fn px_to_pane_cell(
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

fn push_underline(
    instances: &mut Vec<QuadInstance>,
    style: UnderlineStyle,
    lx: f32,
    row_y: f32,
    lw: f32,
    theme: &PaneRenderTheme,
    ul_color: [f32; 4],
) {
    let thick = theme.scale.max(1.0);
    match style {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => {
            GpuState::push_rect(
                instances,
                lx,
                row_y + theme.cell_h - thick - 1.0,
                lw,
                thick,
                ul_color,
            );
        }
        UnderlineStyle::Double => {
            let y_bot = row_y + theme.cell_h - thick;
            let y_top = (y_bot - 2.0 * thick).max(row_y + theme.cell_h * 0.6);
            GpuState::push_rect(instances, lx, y_bot, lw, thick, ul_color);
            GpuState::push_rect(instances, lx, y_top, lw, thick, ul_color);
        }
        UnderlineStyle::Curly => {
            let curl_h = (3.5 * thick)
                .min(theme.cell_h * 0.35)
                .max(3.0 * theme.scale);
            let y = row_y + theme.cell_h - curl_h;
            let cycles = lw / theme.cell_w.max(4.0);
            GpuState::push_pattern_rect(instances, lx, y, lw, curl_h, cycles, ul_color, 3);
        }
        UnderlineStyle::Dotted => {
            let period = (thick * 2.5).max(3.0);
            let y = row_y + theme.cell_h - thick - 1.0;
            GpuState::push_pattern_rect(instances, lx, y, lw, thick, lw / period, ul_color, 4);
        }
        UnderlineStyle::Dashed => {
            let period = theme.cell_w.max(6.0);
            let y = row_y + theme.cell_h - thick - 1.0;
            GpuState::push_pattern_rect(instances, lx, y, lw, thick, lw / period, ul_color, 5);
        }
    }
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

fn truncate_title(title: &str, max_chars: usize) -> String {
    if title.chars().count() <= max_chars {
        return title.to_owned();
    }
    let mut out: String = title.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ColorScheme;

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
    fn scrollbar_thumb_tracks_offset_and_hides_at_bottom() {
        assert_eq!(scrollbar_thumb_rect(10.0, 200.0, 1.0, 24, 100, 0), None);
        // Dragging inverts the thumb position back to the same offset.
        for off in [1, 37, 50, 99, 100] {
            let (y, _) = scrollbar_thumb_rect(10.0, 200.0, 1.0, 24, 100, off).expect("thumb");
            assert_eq!(
                scrollbar_offset_for_thumb_y(y, 10.0, 200.0, 1.0, 24, 100),
                off
            );
        }
        assert_eq!(
            scrollbar_offset_for_thumb_y(-50.0, 10.0, 200.0, 1.0, 24, 100),
            100
        );
        assert_eq!(
            scrollbar_offset_for_thumb_y(999.0, 10.0, 200.0, 1.0, 24, 100),
            0
        );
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

    #[test]
    fn close_prompt_formats_tab_pane_and_truncates_long_names() {
        assert_eq!(
            format_close_prompt(false, "ssh"),
            "Close tab running \"ssh\"?"
        );
        assert_eq!(
            format_close_prompt(true, "cargo"),
            "Close pane running \"cargo\"?"
        );
        let long = "a-very-long-foreground-binary-name";
        let formatted = format_close_prompt(false, long);
        assert!(formatted.starts_with("Close tab running \""));
        assert!(formatted.ends_with("…\"?"));
    }
}
