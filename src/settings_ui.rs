//! Separate lazy `winit` Settings window rendered with `egui-winit` + `egui-wgpu`.

use std::path::PathBuf;
use std::sync::Arc;

use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::app::format_hotkey_spec;
use crate::config::{ColorScheme, Config, KeymapProfile};
use crate::gpu::GpuState;
use crate::ipc::{self, IpcCommand};
#[cfg(target_os = "macos")]
use crate::platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Hotkey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnboardingStep {
    Style,
    Hotkey,
}

/// Events produced by `SettingsWindow::handle_window_event`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsWindowEvent {
    CloseRequested,
    RedrawRequested,
    CancelHotkeyRecord,
    RecordedHotkey(String),
}

/// Actions requested from `SettingsWindow::render` back to `QuakeApp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    OpenFontPanel,
    OpenKeyboardShortcuts,
    FontChanged,
    HeightChanged,
    TrayIconChanged,
    BeginHotkeyRecord,
    CancelHotkeyRecord,
    ClearHotkey,
    SaveConfig,
    Close,
}

/// Lazy Settings window created on demand (`Cmd+,` / menu) and dropped on close.
pub struct SettingsWindow {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    renderer: egui_wgpu::Renderer,
    modifiers: ModifiersState,
    active_tab: SettingsTab,
    exe_path: PathBuf,
    monospace_fonts: Vec<String>,
    quick_action_installed: bool,
    quick_action_shortcut: Option<String>,
    ipc_verified: bool,
    onboarding_step: Option<OnboardingStep>,
    detected_ctrl_cmd_swap: bool,
    status: Option<String>,
}

impl SettingsWindow {
    pub fn new(
        event_loop: &ActiveEventLoop,
        gpu: &GpuState,
        onboarding: bool,
        detected_ctrl_cmd_swap: bool,
    ) -> Result<Self, String> {
        let attrs = Window::default_attributes()
            .with_title("bliq Settings")
            .with_inner_size(LogicalSize::new(580.0, 600.0))
            .with_resizable(true);

        let window = event_loop
            .create_window(attrs)
            .map(Arc::new)
            .map_err(|e| format!("failed to create settings window: {e}"))?;

        #[cfg(target_os = "macos")]
        platform::configure_settings_window(&*window);

        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let surface = gpu
            .instance()
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("failed to create settings surface: {e}"))?;

        let caps = surface.get_capabilities(gpu.adapter());
        let format = gpu.surface_format();
        let alpha_mode = [
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::Auto,
        ]
        .into_iter()
        .find(|m| caps.alpha_modes.contains(m))
        .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface.configure(gpu.device(), &surface_config);

        let egui_ctx = egui::Context::default();
        let scale = window.scale_factor() as f32;
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &*window,
            Some(scale),
            None,
            None,
        );
        let renderer =
            egui_wgpu::Renderer::new(gpu.device(), format, egui_wgpu::RendererOptions::default());

        let exe_path =
            stable_exe_path(std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bliq")));
        #[cfg(target_os = "macos")]
        let monospace_fonts = platform::available_monospace_fonts();
        #[cfg(not(target_os = "macos"))]
        let monospace_fonts = vec!["Monaco".to_owned()];
        #[cfg(target_os = "macos")]
        let (quick_action_installed, quick_action_shortcut) = (
            platform::quick_action_installed(),
            platform::quick_action_shortcut(),
        );
        #[cfg(not(target_os = "macos"))]
        let (quick_action_installed, quick_action_shortcut) = (false, None);

        let hotkey_setup_complete = quick_action_installed && quick_action_shortcut.is_some();

        window.request_redraw();

        Ok(Self {
            window,
            surface,
            surface_config,
            egui_ctx,
            egui_state,
            renderer,
            modifiers: ModifiersState::empty(),
            active_tab: if !onboarding && detected_ctrl_cmd_swap {
                SettingsTab::General
            } else if !hotkey_setup_complete {
                SettingsTab::Hotkey
            } else {
                SettingsTab::General
            },
            exe_path,
            monospace_fonts,
            quick_action_installed,
            quick_action_shortcut,
            ipc_verified: false,
            onboarding_step: onboarding.then_some(OnboardingStep::Style),
            detected_ctrl_cmd_swap,
            status: None,
        })
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    pub fn set_floating(&self, floating: bool) {
        #[cfg(target_os = "macos")]
        platform::set_auxiliary_window_floating(&*self.window, floating);
        #[cfg(not(target_os = "macos"))]
        let _ = floating;
    }

    pub fn focus(&self) {
        #[cfg(target_os = "macos")]
        platform::focus_auxiliary_window(&*self.window);
        self.window.focus_window();
        self.window.request_redraw();
    }

    pub fn request_redraw(&self) {
        self.window.request_redraw();
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some(msg.into());
        self.window.request_redraw();
    }

    fn refresh_quick_action_status(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.quick_action_installed = platform::quick_action_installed();
            self.quick_action_shortcut = platform::quick_action_shortcut();
        }
        self.window.request_redraw();
    }

    pub fn resize(&mut self, device: &wgpu::Device, width_px: u32, height_px: u32) {
        let width = width_px.max(1);
        let height = height_px.max(1);
        if width != self.surface_config.width || height != self.surface_config.height {
            self.surface_config.width = width;
            self.surface_config.height = height;
            self.surface.configure(device, &self.surface_config);
        }
        self.window.request_redraw();
    }

    pub fn handle_window_event(
        &mut self,
        event: &WindowEvent,
        gpu: &GpuState,
        recording_hotkey: bool,
    ) -> Option<SettingsWindowEvent> {
        match event {
            WindowEvent::CloseRequested => return Some(SettingsWindowEvent::CloseRequested),
            WindowEvent::Resized(size) => {
                self.resize(gpu.device(), size.width, size.height);
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::Focused(true) => {
                self.set_floating(true);
                self.refresh_quick_action_status();
            }
            WindowEvent::RedrawRequested => return Some(SettingsWindowEvent::RedrawRequested),
            WindowEvent::KeyboardInput { event: key_ev, .. }
                if recording_hotkey && key_ev.state == ElementState::Pressed =>
            {
                if matches!(key_ev.logical_key, WinitKey::Named(NamedKey::Escape)) {
                    return Some(SettingsWindowEvent::CancelHotkeyRecord);
                }
                if let Some(spec) = format_hotkey_spec(&key_ev.logical_key, self.modifiers) {
                    return Some(SettingsWindowEvent::RecordedHotkey(spec));
                }
                return None;
            }
            _ => {}
        }

        let resp = self.egui_state.on_window_event(&self.window, event);
        if resp.repaint {
            self.window.request_redraw();
        }
        None
    }

    pub fn render(
        &mut self,
        gpu: &GpuState,
        config: &mut Config,
        available_shells: &[String],
        recording_hotkey: bool,
    ) -> Vec<SettingsAction> {
        let mut actions = Vec::new();
        let raw_input = self.egui_state.take_egui_input(&self.window);

        let egui_ctx = self.egui_ctx.clone();
        let mut full_output = egui_ctx.run_ui(raw_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                if let Some(step) = self.onboarding_step {
                    self.draw_onboarding_wizard(ui, step, config, recording_hotkey, &mut actions);
                    return;
                }

                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.active_tab, SettingsTab::General, "General");
                    ui.selectable_value(&mut self.active_tab, SettingsTab::Hotkey, "Hotkey");
                });
                ui.separator();

                if self.detected_ctrl_cmd_swap
                    && !config.ctrl_cmd_swap_prompt_dismissed
                    && config.keymap_profile != KeymapProfile::LinuxSwapped
                {
                    egui::Frame::group(ui.style())
                        .fill(egui::Color32::from_rgb(35, 52, 72))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.colored_label(
                                egui::Color32::from_rgb(136, 192, 208),
                                egui::RichText::new("Detected macOS Ctrl/Cmd modifier swap")
                                    .strong(),
                            );
                            ui.label(
                                "Enable full Linux / Yakuake emulation (Ctrl+D/C/W/R, Ctrl+Shift+T/W/C/V, Shift+Left/Right, Ctrl+Arrows)?",
                            );
                            ui.horizontal(|ui| {
                                if ui.button("Enable Linux / Yakuake mode").clicked() {
                                    config.apply_keymap_profile(KeymapProfile::LinuxSwapped);
                                    config.ctrl_cmd_swap_prompt_dismissed = true;
                                    self.detected_ctrl_cmd_swap = false;
                                    actions.push(SettingsAction::SaveConfig);
                                }
                                if ui.button("Keep current profile").clicked() {
                                    config.ctrl_cmd_swap_prompt_dismissed = true;
                                    self.detected_ctrl_cmd_swap = false;
                                    actions.push(SettingsAction::SaveConfig);
                                }
                            });
                        });
                    ui.add_space(6.0);
                }

                match self.active_tab {
                    SettingsTab::General => {
                        self.draw_general_tab(ui, config, available_shells, &mut actions);
                    }
                    SettingsTab::Hotkey => {
                        self.draw_hotkey_tab(ui, config, recording_hotkey, &mut actions);
                    }
                }

                ui.add_space(10.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        actions.push(SettingsAction::SaveConfig);
                    }
                    if ui.button("Close").clicked() {
                        actions.push(SettingsAction::Close);
                    }
                    if let Some(msg) = &self.status {
                        ui.label(egui::RichText::new(msg).small());
                    }
                });
            });
        });

        self.egui_state
            .handle_platform_output(&self.window, full_output.platform_output);

        let paint_jobs = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);

        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point: full_output.pixels_per_point,
        };

        // Drain both sets: epaint debug-asserts that a dropped `TexturesDelta` is empty.
        for (id, deltas) in full_output.textures_delta.set.drain() {
            for image_delta in &deltas {
                self.renderer
                    .update_texture(gpu.device(), gpu.queue(), id, image_delta);
            }
        }
        let textures_to_free = std::mem::take(&mut full_output.textures_delta.free);

        let mut encoder = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bliq-settings-encoder"),
            });

        let extra_cmds = self.renderer.update_buffers(
            gpu.device(),
            gpu.queue(),
            &mut encoder,
            &paint_jobs,
            &screen_descriptor,
        );

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => Some((frame, false)),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => Some((frame, true)),
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(gpu.device(), &self.surface_config);
                self.window.request_redraw();
                None
            }
            _ => None,
        };
        if let Some((frame, suboptimal)) = frame {
            let view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());

            {
                let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("bliq-settings-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.1,
                                g: 0.11,
                                b: 0.14,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                let mut static_pass = pass.forget_lifetime();
                self.renderer
                    .render(&mut static_pass, &paint_jobs, &screen_descriptor);
            }

            drop(view);
            gpu.queue().submit(
                extra_cmds
                    .into_iter()
                    .chain(std::iter::once(encoder.finish())),
            );
            gpu.queue().present(frame);

            if suboptimal {
                self.surface.configure(gpu.device(), &self.surface_config);
            }
        }

        for id in &textures_to_free {
            self.renderer.free_texture(id);
        }

        actions
    }

    fn draw_general_tab(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut Config,
        available_shells: &[String],
        actions: &mut Vec<SettingsAction>,
    ) {
        let max_scroll_h = (ui.available_height() - 42.0).max(180.0);
        egui::ScrollArea::vertical()
            .max_height(max_scroll_h)
            .show(ui, |ui| {
                ui.strong("Appearance");
                ui.add_space(4.0);
                egui::Grid::new("settings_appearance_grid")
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Font (monospace):");
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt("font_monospace_combo")
                                .selected_text(&config.font_family)
                                .width(220.0)
                                .show_ui(ui, |ui| {
                                    for font in &self.monospace_fonts {
                                        if ui
                                            .selectable_value(
                                                &mut config.font_family,
                                                font.clone(),
                                                font,
                                            )
                                            .changed()
                                        {
                                            actions.push(SettingsAction::FontChanged);
                                        }
                                    }
                                });
                            if ui.button("All Fonts...").clicked() {
                                actions.push(SettingsAction::OpenFontPanel);
                            }
                        });
                        ui.end_row();

                        ui.label("Font size (pt):");
                        if ui
                            .add(egui::Slider::new(&mut config.font_size, 10.0..=28.0).step_by(0.5))
                            .changed()
                        {
                            actions.push(SettingsAction::FontChanged);
                        }
                        ui.end_row();

                        ui.label("Color scheme:");
                        egui::ComboBox::from_id_salt("color_scheme_combo")
                            .selected_text(config.color_scheme.label())
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                for scheme in ColorScheme::ALL {
                                    ui.selectable_value(
                                        &mut config.color_scheme,
                                        scheme,
                                        scheme.label(),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Opacity:");
                        ui.add(egui::Slider::new(&mut config.opacity, 0.25..=1.0).step_by(0.01));
                        ui.end_row();

                        ui.label("Screen height:");
                        if ui
                            .add(
                                egui::Slider::new(&mut config.height_ratio, 0.25..=1.0)
                                    .step_by(0.05),
                            )
                            .changed()
                        {
                            actions.push(SettingsAction::HeightChanged);
                        }
                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.strong("Terminal & Session");
                ui.add_space(4.0);
                egui::Grid::new("settings_terminal_grid")
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Keyboard profile:");
                        let mut selected_profile = config.keymap_profile;
                        egui::ComboBox::from_id_salt("keymap_profile_combo")
                            .selected_text(config.keymap_profile.label())
                            .width(240.0)
                            .show_ui(ui, |ui| {
                                for profile in KeymapProfile::ALL {
                                    if ui
                                        .selectable_value(
                                            &mut selected_profile,
                                            profile,
                                            profile.label(),
                                        )
                                        .changed()
                                    {
                                        config.apply_keymap_profile(selected_profile);
                                        config.ctrl_cmd_swap_prompt_dismissed = true;
                                        self.detected_ctrl_cmd_swap = false;
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label("Hot scrollback (lines):");
                        ui.add(
                            egui::DragValue::new(&mut config.hot_scrollback_lines)
                                .range(500..=20000)
                                .speed(100),
                        );
                        ui.end_row();

                        ui.label("Default shell:");
                        let selected_label = config.shell.as_deref().unwrap_or("Auto ($SHELL)");
                        egui::ComboBox::from_id_salt("settings_shell_combo")
                            .selected_text(selected_label)
                            .width(240.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut config.shell, None, "Auto ($SHELL)");
                                for shell in available_shells {
                                    ui.selectable_value(
                                        &mut config.shell,
                                        Some(shell.clone()),
                                        shell,
                                    );
                                }
                            });
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.checkbox(&mut config.hide_on_focus_loss, "Hide on focus loss");
                ui.checkbox(
                    &mut config.notifications,
                    "Notify on bell / OSC 9 when hidden",
                );
                if ui
                    .checkbox(&mut config.show_menu_bar_icon, "Show menu bar icon")
                    .changed()
                {
                    actions.push(SettingsAction::TrayIconChanged);
                }
                ui.add_enabled_ui(config.keymap_profile != KeymapProfile::LinuxSwapped, |ui| {
                    ui.checkbox(
                        &mut config.cmd_c_sends_sigint_without_selection,
                        "Cmd+C sends Ctrl+C without selection",
                    );
                });
                ui.checkbox(
                    &mut config.middle_click_paste,
                    "Middle-click pastes selection / clipboard",
                );
                ui.checkbox(
                    &mut config.restore_session,
                    "Restore tabs, CWD & scrollback on startup",
                );
                ui.add_enabled_ui(config.restore_session, |ui| {
                    ui.checkbox(
                        &mut config.restore_ssh_sessions,
                        "Pre-fill SSH commands on restore",
                    );
                });

                ui.add_space(4.0);
                let hint = format!(
                    "{} Full list: README → Keyboard Shortcuts.",
                    config.keymap_profile.description()
                );
                ui.label(egui::RichText::new(hint).small().weak());
            });
    }

    fn draw_onboarding_wizard(
        &mut self,
        ui: &mut egui::Ui,
        step: OnboardingStep,
        config: &mut Config,
        recording_hotkey: bool,
        actions: &mut Vec<SettingsAction>,
    ) {
        let step_label = match step {
            OnboardingStep::Style => "Step 1 of 2 — Keyboard & Style",
            OnboardingStep::Hotkey => "Step 2 of 2 — Drop-Down Hotkey",
        };
        ui.horizontal(|ui| {
            ui.heading("Welcome to bliq");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(step_label)
                        .color(egui::Color32::from_rgb(136, 192, 208))
                        .strong(),
                );
            });
        });
        ui.separator();

        match step {
            OnboardingStep::Style => {
                self.draw_onboarding_style_step(ui, config, actions);
            }
            OnboardingStep::Hotkey => {
                self.draw_onboarding_hotkey_step(ui, config, recording_hotkey, actions);
            }
        }
    }

    fn draw_onboarding_style_step(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut Config,
        actions: &mut Vec<SettingsAction>,
    ) {
        let max_scroll_h = (ui.available_height() - 42.0).max(180.0);
        egui::ScrollArea::vertical()
            .max_height(max_scroll_h)
            .show(ui, |ui| {
                ui.strong("How do you want bliq to behave?");
                ui.label(
                    egui::RichText::new(
                        "Choose the preset that matches your keyboard and habits. You can change everything anytime in Settings.",
                    )
                    .small()
                    .weak(),
                );
                ui.add_space(8.0);

                let cards = [
                    (KeymapProfile::Macos, false),
                    (KeymapProfile::Linux, false),
                    (KeymapProfile::LinuxSwapped, self.detected_ctrl_cmd_swap),
                ];

                for (profile, detected) in cards {
                    let selected = config.keymap_profile == profile;
                    let fill = if selected {
                        egui::Color32::from_rgb(35, 52, 72)
                    } else {
                        ui.style().visuals.faint_bg_color
                    };
                    let stroke = if selected {
                        egui::Stroke::new(1.5, egui::Color32::from_rgb(136, 192, 208))
                    } else {
                        ui.style().visuals.widgets.noninteractive.bg_stroke
                    };

                    let mut radio_clicked = false;
                    let frame_resp = egui::Frame::group(ui.style())
                        .fill(fill)
                        .stroke(stroke)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if ui
                                    .radio(selected, egui::RichText::new(profile.label()).strong())
                                    .clicked()
                                {
                                    radio_clicked = true;
                                }
                                if detected {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(130, 210, 140),
                                                egui::RichText::new("Detected on this Mac")
                                                    .small()
                                                    .strong(),
                                            );
                                        },
                                    );
                                }
                            });
                            ui.label(egui::RichText::new(profile.description()).small());
                        });

                    let card_clicked = frame_resp
                        .response
                        .interact(egui::Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked();
                    if radio_clicked || card_clicked {
                        config.apply_keymap_profile(profile);
                    }
                    ui.add_space(6.0);
                }

                ui.add_space(4.0);
                if ui
                    .checkbox(&mut config.show_menu_bar_icon, "Show menu bar icon")
                    .changed()
                {
                    actions.push(SettingsAction::TrayIconChanged);
                }
                ui.label(
                    egui::RichText::new("Helpful on MacBooks before you set a custom hotkey.")
                        .small()
                        .weak(),
                );
            });

        ui.add_space(10.0);
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Next: Hotkey →").clicked() {
                self.onboarding_step = Some(OnboardingStep::Hotkey);
            }
            if ui.button("Skip & Finish").clicked() {
                actions.push(SettingsAction::SaveConfig);
                actions.push(SettingsAction::Close);
            }
            if let Some(msg) = &self.status {
                ui.label(egui::RichText::new(msg).small());
            }
        });
    }

    fn draw_onboarding_hotkey_step(
        &mut self,
        ui: &mut egui::Ui,
        config: &Config,
        recording_hotkey: bool,
        actions: &mut Vec<SettingsAction>,
    ) {
        let max_scroll_h = (ui.available_height() - 42.0).max(180.0);
        egui::ScrollArea::vertical()
            .max_height(max_scroll_h)
            .show(ui, |ui| {
                let tip = match config.keymap_profile {
                    KeymapProfile::Macos | KeymapProfile::Linux => {
                        "Default is F12. On MacBooks, F12 controls volume unless standard function keys are enabled — click 'Change hotkey...' to bind Option+Space or Ctrl+` instead."
                    }
                    KeymapProfile::LinuxSwapped => {
                        "Default is F12 (Yakuake style). Click 'Change hotkey...' to pick another key, or install the Quick Action below so it works in password prompts."
                    }
                };
                egui::Frame::group(ui.style())
                    .fill(egui::Color32::from_rgb(35, 52, 72))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.colored_label(
                            egui::Color32::from_rgb(136, 192, 208),
                            egui::RichText::new(tip).strong(),
                        );
                    });
                ui.add_space(8.0);
                self.draw_hotkey_controls(ui, config, recording_hotkey, actions);
            });

        ui.add_space(10.0);
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("← Back").clicked() {
                if recording_hotkey {
                    actions.push(SettingsAction::CancelHotkeyRecord);
                }
                self.onboarding_step = Some(OnboardingStep::Style);
            }
            if ui.button("Finish").clicked() {
                actions.push(SettingsAction::SaveConfig);
                actions.push(SettingsAction::Close);
            }
            if let Some(msg) = &self.status {
                ui.label(egui::RichText::new(msg).small());
            }
        });
    }

    fn draw_hotkey_tab(
        &mut self,
        ui: &mut egui::Ui,
        config: &Config,
        recording_hotkey: bool,
        actions: &mut Vec<SettingsAction>,
    ) {
        let max_scroll_h = (ui.available_height() - 42.0).max(180.0);
        egui::ScrollArea::vertical()
            .max_height(max_scroll_h)
            .show(ui, |ui| {
                self.draw_hotkey_controls(ui, config, recording_hotkey, actions);
            });
    }

    fn draw_hotkey_controls(
        &mut self,
        ui: &mut egui::Ui,
        config: &Config,
        recording_hotkey: bool,
        actions: &mut Vec<SettingsAction>,
    ) {
        let green = egui::Color32::from_rgb(130, 210, 140);
        let amber = egui::Color32::from_rgb(235, 190, 95);

        let target_key = config.hotkey.as_deref().unwrap_or("your shortcut");
        let step1_done = self.quick_action_installed;
        let step2_done = self.quick_action_shortcut.is_some();
        let step3_done = self.ipc_verified;
        let done_count = u8::from(step1_done) + u8::from(step2_done) + u8::from(step3_done);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.strong("Primary Global Hotkey (< 1 ms)");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let current = config.hotkey.as_deref().unwrap_or("Disabled");
                ui.code(current);

                if recording_hotkey {
                    let cancel_btn = egui::Button::new("Press any key now... (Esc cancels)")
                        .fill(egui::Color32::from_rgb(59, 95, 138));
                    if ui.add(cancel_btn).clicked() {
                        actions.push(SettingsAction::CancelHotkeyRecord);
                    }
                } else {
                    if ui.button("Change hotkey...").clicked() {
                        actions.push(SettingsAction::BeginHotkeyRecord);
                    }
                    if config.hotkey.is_some() && ui.button("Disable").clicked() {
                        actions.push(SettingsAction::ClearHotkey);
                    }
                }
            });
            if recording_hotkey {
                ui.label(
                    egui::RichText::new("Waiting for key or combo (e.g. F12, Option+Space)...")
                        .color(egui::Color32::from_rgb(136, 192, 208)),
                );
            }
            ui.add_space(2.0);
            ui.label(
                "Works immediately in normal apps; macOS only blocks it inside password fields / Secure Input.",
            );
        });

        ui.add_space(10.0);
        ui.heading("Password Fields / Secure Input (macOS Quick Action)");
        ui.add_space(4.0);
        if done_count == 3 {
            ui.colored_label(
                green,
                egui::RichText::new("All steps completed (3 / 3)").strong(),
            );
        } else {
            ui.colored_label(
                amber,
                egui::RichText::new(format!("Progress: {done_count} / 3 steps completed")).strong(),
            );
        }
        ui.add_space(4.0);
        ui.label(format!(
            "Adding the built-in macOS Quick Action makes {target_key} work even inside password prompts \
             or sudo, and both run together safely without double-toggling (450 ms deduplication)."
        ));

        ui.add_space(10.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            draw_step_header(
                ui,
                "Step 1 — Install macOS Quick Action",
                step1_done,
                green,
                amber,
            );
            ui.add_space(4.0);
            if step1_done {
                ui.colored_label(
                    green,
                    "Installed in ~/Library/Services/Toggle bliq.workflow",
                );
            } else {
                ui.colored_label(amber, "Not installed yet");
            }
            ui.add_space(4.0);
            let btn_label = if step1_done {
                "Reinstall Quick Action"
            } else {
                "Install Quick Action"
            };
            #[cfg(target_os = "macos")]
            if ui.button(btn_label).clicked() {
                match platform::install_quick_action(&self.exe_path) {
                    Ok(path) => {
                        self.status = Some(format!("Installed: {}", path.display()));
                        self.refresh_quick_action_status();
                    }
                    Err(err) => self.status = Some(format!("Install failed: {err}")),
                }
            }
        });

        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            draw_step_header(
                ui,
                &format!("Step 2 — Assign {target_key} in macOS System Settings"),
                step2_done,
                green,
                amber,
            );
            ui.add_space(4.0);
            if let Some(sc) = &self.quick_action_shortcut {
                ui.colored_label(green, format!("Assigned shortcut: {sc}"));
            } else {
                ui.colored_label(amber, "No shortcut assigned yet");
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                #[cfg(target_os = "macos")]
                if ui.button("Open Keyboard Shortcuts").clicked() {
                    actions.push(SettingsAction::OpenKeyboardShortcuts);
                }
                if ui.button("Check status").clicked() {
                    self.refresh_quick_action_status();
                }
            });
            ui.add_space(6.0);
            ui.label("1. Click Open Keyboard Shortcuts above.");
            ui.label("2. In the left sidebar, click Services (Služby).");
            ui.label("3. Expand General (Obecné) and make sure Toggle bliq is checked.");
            ui.label(format!(
                "4. On the right side of that row, double-click \"none\" (\"žádná\"), press {target_key}, and click Done (Hotovo)."
            ));
            ui.label("5. Return to this window — the status above updates automatically.");
        });

        ui.add_space(8.0);
        let sock = ipc::default_socket_path();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            draw_step_header(ui, "Step 3 — Verify IPC Toggle", step3_done, green, amber);
            ui.add_space(4.0);
            if ui.button("Test IPC Toggle").clicked() {
                match ipc::send_command(&sock, IpcCommand::Toggle) {
                    Ok(()) => {
                        self.ipc_verified = true;
                        self.status = Some("IPC toggle sent successfully".to_owned());
                    }
                    Err(err) => {
                        self.ipc_verified = false;
                        self.status = Some(format!("IPC error: {err}"));
                    }
                }
            }
            ui.add_space(4.0);
            ui.label(format!(
                "To verify Secure Input end-to-end, click any password field (or run `sudo -v` in another terminal) and press {target_key}."
            ));
        });

        ui.add_space(8.0);
        egui::CollapsingHeader::new("Diagnostics")
            .default_open(false)
            .show(ui, |ui| {
                ui.label(format!(
                    "Built-in hotkey: {}",
                    config.hotkey.as_deref().unwrap_or("Disabled")
                ));
                ui.label(format!("Binary: {}", self.exe_path.display()));
                ui.label(format!("IPC socket: {}", sock.display()));
            });
    }
}

fn draw_step_header(
    ui: &mut egui::Ui,
    title: &str,
    done: bool,
    green: egui::Color32,
    amber: egui::Color32,
) {
    ui.horizontal(|ui| {
        if done {
            ui.colored_label(green, egui::RichText::new("[DONE]").strong());
        } else {
            ui.colored_label(amber, egui::RichText::new("[TODO]").strong());
        }
        ui.strong(title);
    });
}

fn homebrew_linked_candidate(exe: &std::path::Path) -> Option<PathBuf> {
    let (prefix, _) = exe.to_str()?.split_once("/Cellar/bliq/")?;
    Some(PathBuf::from(prefix).join("bin").join("bliq"))
}

fn stable_exe_path(exe: PathBuf) -> PathBuf {
    match homebrew_linked_candidate(&exe) {
        Some(linked) if linked.exists() => linked,
        _ => exe,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn homebrew_linked_candidate_maps_cellar_paths_to_stable_bin() {
        assert_eq!(
            homebrew_linked_candidate(Path::new("/opt/homebrew/Cellar/bliq/0.1.0/bin/bliq")),
            Some(PathBuf::from("/opt/homebrew/bin/bliq"))
        );
        assert_eq!(
            homebrew_linked_candidate(Path::new("/usr/local/Cellar/bliq/0.2.0/bin/bliq")),
            Some(PathBuf::from("/usr/local/bin/bliq"))
        );
        assert_eq!(
            homebrew_linked_candidate(Path::new("./target/release/bliq")),
            None
        );
    }
}
