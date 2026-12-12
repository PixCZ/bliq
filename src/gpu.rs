use std::sync::Arc;

use bytemuck::{Pod, Zeroable};

use crate::glyphs::{ATLAS_SIZE, CellMetrics, GlyphAtlas, GlyphKey};

const INITIAL_INSTANCE_CAPACITY: usize = 4096;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct QuadInstance {
    pub pos_px: [f32; 2],
    pub size_px: [f32; 2],
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub color: [f32; 4],
    /// `0` = solid rect, `1` = monochrome glyph tinted by `color`, `2` = full-color glyph,
    /// `3` = undercurl sine wave, `4` = dotted underline, `5` = dashed underline.
    pub flags: u32,
    pub _pad: [u32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    screen_size_px: [f32; 2],
    _pad: [f32; 2],
}

const QUAD_SHADER: &str = r#"
struct Uniforms {
    screen_size_px: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var atlas_samp: sampler;

struct VsIn {
    @builtin(vertex_index) vid: u32,
    @location(0) pos_px: vec2<f32>,
    @location(1) size_px: vec2<f32>,
    @location(2) uv_min: vec2<f32>,
    @location(3) uv_max: vec2<f32>,
    @location(4) color: vec4<f32>,
    @location(5) flags: u32,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) flags: u32,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var indices = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
    let corner_id = indices[in.vid];
    let unit = vec2<f32>(f32(corner_id & 1u), f32((corner_id >> 1u) & 1u));
    let px = in.pos_px + unit * in.size_px;
    let ndc = vec2<f32>(
        (px.x / uniforms.screen_size_px.x) * 2.0 - 1.0,
        1.0 - (px.y / uniforms.screen_size_px.y) * 2.0,
    );

    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(in.uv_min, in.uv_max, unit);
    out.color = in.color;
    out.flags = in.flags;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let tex = textureSample(atlas_tex, atlas_samp, in.uv);
    let duv_y = fwidth(in.uv.y);
    if in.flags == 0u {
        return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
    }
    if in.flags == 1u {
        let a = in.color.a * tex.a;
        return vec4<f32>(in.color.rgb * a, a);
    }
    if in.flags == 3u {
        let wave_y = 0.5 + 0.30 * sin(in.uv.x * 6.2831853);
        let dy = abs(in.uv.y - wave_y);
        let fw = max(duv_y, 0.08);
        let cov = 1.0 - smoothstep(0.16 - fw * 0.5, 0.16 + fw * 0.5, dy);
        let a = in.color.a * cov;
        return vec4<f32>(in.color.rgb * a, a);
    }
    if in.flags == 4u {
        let cov = select(0.0, 1.0, fract(in.uv.x) < 0.45);
        let a = in.color.a * cov;
        return vec4<f32>(in.color.rgb * a, a);
    }
    if in.flags == 5u {
        let cov = select(0.0, 1.0, fract(in.uv.x) < 0.60);
        let a = in.color.a * cov;
        return vec4<f32>(in.color.rgb * a, a);
    }
    return vec4<f32>(tex.rgb * in.color.a, tex.a * in.color.a);
}
"#;

const INSTANCE_ATTRS: [wgpu::VertexAttribute; 6] = [
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 0,
        shader_location: 0,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 8,
        shader_location: 1,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 16,
        shader_location: 2,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 24,
        shader_location: 3,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 32,
        shader_location: 4,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: 48,
        shader_location: 5,
    },
];

pub struct GpuState {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    atlas_tex: wgpu::Texture,
    instance_buf: wgpu::Buffer,
    instance_capacity: usize,
    pub atlas: GlyphAtlas,
    scale_factor: f32,
}

impl GpuState {
    pub fn new(
        window: Arc<winit::window::Window>,
        font_family: &str,
        font_size_pt: f32,
    ) -> Result<Self, String> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let scale_factor = window.scale_factor() as f32;

        let backends = if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::PRIMARY
        };
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("failed to create wgpu surface: {e}"))?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(|e| format!("failed to find GPU adapter: {e}"))?;

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("bliq-device"),
            ..Default::default()
        }))
        .map_err(|e| format!("failed to request GPU device: {e}"))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| String::from("surface supports no texture formats"))?;

        let alpha_mode = [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
            wgpu::CompositeAlphaMode::Auto,
        ]
        .into_iter()
        .find(|m| caps.alpha_modes.contains(m))
        .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let config = wgpu::SurfaceConfiguration {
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
        surface.configure(&device, &config);

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bliq-uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        write_uniforms(&queue, &uniform_buf, width, height);

        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bliq-glyph-atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bliq-atlas-sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bliq-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bliq-bg"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("bliq-quad-shader"),
            source: wgpu::ShaderSource::Wgsl(QUAD_SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("bliq-pipeline-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bliq-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<QuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &INSTANCE_ATTRS,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let instance_buf = create_instance_buffer(&device, INITIAL_INSTANCE_CAPACITY);
        let atlas = GlyphAtlas::new(font_family, font_size_pt, scale_factor);

        Ok(Self {
            instance,
            adapter,
            surface,
            device,
            queue,
            config,
            pipeline,
            uniform_buf,
            bind_group,
            atlas_tex,
            instance_buf,
            instance_capacity: INITIAL_INSTANCE_CAPACITY,
            atlas,
            scale_factor,
        })
    }

    pub fn resize(
        &mut self,
        width_px: u32,
        height_px: u32,
        scale_factor: f32,
        font_family: &str,
        font_size_pt: f32,
    ) {
        let width = width_px.max(1);
        let height = height_px.max(1);
        if width != self.config.width || height != self.config.height {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
        }
        self.scale_factor = scale_factor;
        self.atlas.set_font(font_family, font_size_pt, scale_factor);
        write_uniforms(&self.queue, &self.uniform_buf, width, height);
    }

    pub fn reconfigure(&self) {
        self.surface.configure(&self.device, &self.config);
    }

    pub fn set_font(&mut self, font_family: &str, font_size_pt: f32) {
        self.atlas
            .set_font(font_family, font_size_pt, self.scale_factor);
    }

    pub fn begin_frame(&mut self) {
        self.atlas.begin_frame();
    }

    pub fn atlas_was_full(&self) -> bool {
        self.atlas.is_full()
    }

    pub fn metrics(&self) -> CellMetrics {
        self.atlas.metrics()
    }

    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    pub fn surface_size_px(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.instance
    }

    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.adapter
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn surface_format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    pub fn push_rect(
        instances: &mut Vec<QuadInstance>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: [f32; 4],
    ) {
        instances.push(QuadInstance {
            pos_px: [x, y],
            size_px: [w, h],
            uv_min: [0.0, 0.0],
            uv_max: [0.0, 0.0],
            color,
            flags: 0,
            _pad: [0; 3],
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "pattern rect forwards quad geometry, horizontal cycle count, color, and shader mode"
    )]
    pub fn push_pattern_rect(
        instances: &mut Vec<QuadInstance>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        cycles_x: f32,
        color: [f32; 4],
        flags: u32,
    ) {
        instances.push(QuadInstance {
            pos_px: [x, y],
            size_px: [w, h],
            uv_min: [0.0, 0.0],
            uv_max: [cycles_x, 1.0],
            color,
            flags,
            _pad: [0; 3],
        });
    }

    /// Renders Box Drawing (`U+2500..=U+257F`) and core Block Elements (`U+2580..=U+2590`) as
    /// pixel-snapped cell-spanning quads so TUI lines (`mc`, `htop`, `tmux`) meet with zero gaps.
    pub fn push_box_drawing(
        instances: &mut Vec<QuadInstance>,
        ch: char,
        cell: [f32; 4],
        scale: f32,
        color: [f32; 4],
    ) -> bool {
        if !('\u{2500}'..='\u{259F}').contains(&ch) {
            return false;
        }
        let [x, y, cw, ch_px] = cell;
        match ch {
            '█' => {
                Self::push_rect(instances, x, y, cw, ch_px, color);
                return true;
            }
            '▀' => {
                let top_h = (ch_px * 0.5).round();
                Self::push_rect(instances, x, y, cw, top_h, color);
                return true;
            }
            '▄' => {
                let top_h = (ch_px * 0.5).round();
                Self::push_rect(instances, x, y + top_h, cw, (ch_px - top_h).max(1.0), color);
                return true;
            }
            '▌' => {
                let left_w = (cw * 0.5).round();
                Self::push_rect(instances, x, y, left_w, ch_px, color);
                return true;
            }
            '▐' => {
                let left_w = (cw * 0.5).round();
                Self::push_rect(
                    instances,
                    x + left_w,
                    y,
                    (cw - left_w).max(1.0),
                    ch_px,
                    color,
                );
                return true;
            }
            _ => {}
        }

        let Some((up, right, down, left)) = box_arms(ch) else {
            return false;
        };

        let t = scale.round().max(1.0);
        let ht = (t * 2.0).min(cw * 0.5).min(ch_px * 0.5).max(t);
        let cx = x + ((cw - t) * 0.5).floor();
        let cy = y + ((ch_px - t) * 0.5).floor();
        let cx_l = (cx - t).max(x);
        let cx_r = (cx + t).min(x + cw - t);
        let cy_t = (cy - t).max(y);
        let cy_b = (cy + t).min(y + ch_px - t);

        let v_min_x = if up == Arm::Double || down == Arm::Double {
            cx_l
        } else if up == Arm::Heavy || down == Arm::Heavy {
            x + ((cw - ht) * 0.5).floor()
        } else {
            cx
        };
        let v_max_x = if up == Arm::Double || down == Arm::Double {
            cx_r + t
        } else if up == Arm::Heavy || down == Arm::Heavy {
            x + ((cw - ht) * 0.5).floor() + ht
        } else {
            cx + t
        };

        let h_min_y = if left == Arm::Double || right == Arm::Double {
            cy_t
        } else if left == Arm::Heavy || right == Arm::Heavy {
            y + ((ch_px - ht) * 0.5).floor()
        } else {
            cy
        };
        let h_max_y = if left == Arm::Double || right == Arm::Double {
            cy_b + t
        } else if left == Arm::Heavy || right == Arm::Heavy {
            y + ((ch_px - ht) * 0.5).floor() + ht
        } else {
            cy + t
        };

        // Vertical axis strokes (up -> y, down -> y + ch_px).
        if up == Arm::Double || down == Arm::Double {
            let l_top = if up == Arm::Double {
                y
            } else if left != Arm::None {
                h_min_y
            } else {
                h_max_y - t
            };
            let l_bot = if down == Arm::Double {
                y + ch_px
            } else if left != Arm::None {
                h_max_y
            } else {
                h_min_y + t
            };
            if left == Arm::Double && up == Arm::Double && down == Arm::Double {
                Self::push_rect(instances, cx_l, y, t, cy_t + t - y, color);
                Self::push_rect(instances, cx_l, cy_b, t, y + ch_px - cy_b, color);
            } else if l_bot > l_top {
                Self::push_rect(instances, cx_l, l_top, t, l_bot - l_top, color);
            }

            let r_top = if up == Arm::Double {
                y
            } else if right != Arm::None {
                h_min_y
            } else {
                h_max_y - t
            };
            let r_bot = if down == Arm::Double {
                y + ch_px
            } else if right != Arm::None {
                h_max_y
            } else {
                h_min_y + t
            };
            if right == Arm::Double && up == Arm::Double && down == Arm::Double {
                Self::push_rect(instances, cx_r, y, t, cy_t + t - y, color);
                Self::push_rect(instances, cx_r, cy_b, t, y + ch_px - cy_b, color);
            } else if r_bot > r_top {
                Self::push_rect(instances, cx_r, r_top, t, r_bot - r_top, color);
            }
        } else {
            let v_w = if up == Arm::Heavy || down == Arm::Heavy {
                ht
            } else {
                t
            };
            let vx = x + ((cw - v_w) * 0.5).floor();
            let v_top = if up != Arm::None { y } else { h_min_y };
            let v_bot = if down != Arm::None {
                y + ch_px
            } else {
                h_max_y
            };
            if (up != Arm::None || down != Arm::None) && v_bot > v_top {
                Self::push_rect(instances, vx, v_top, v_w, v_bot - v_top, color);
            }
        }

        // Horizontal axis strokes (left -> x, right -> x + cw).
        if left == Arm::Double || right == Arm::Double {
            let t_left = if left == Arm::Double {
                x
            } else if up != Arm::None {
                v_min_x
            } else {
                v_max_x - t
            };
            let t_right = if right == Arm::Double {
                x + cw
            } else if up != Arm::None {
                v_max_x
            } else {
                v_min_x + t
            };
            if up == Arm::Double && left == Arm::Double && right == Arm::Double {
                Self::push_rect(instances, x, cy_t, cx_l + t - x, t, color);
                Self::push_rect(instances, cx_r, cy_t, x + cw - cx_r, t, color);
            } else if t_right > t_left {
                Self::push_rect(instances, t_left, cy_t, t_right - t_left, t, color);
            }

            let b_left = if left == Arm::Double {
                x
            } else if down != Arm::None {
                v_min_x
            } else {
                v_max_x - t
            };
            let b_right = if right == Arm::Double {
                x + cw
            } else if down != Arm::None {
                v_max_x
            } else {
                v_min_x + t
            };
            if down == Arm::Double && left == Arm::Double && right == Arm::Double {
                Self::push_rect(instances, x, cy_b, cx_l + t - x, t, color);
                Self::push_rect(instances, cx_r, cy_b, x + cw - cx_r, t, color);
            } else if b_right > b_left {
                Self::push_rect(instances, b_left, cy_b, b_right - b_left, t, color);
            }
        } else {
            let h_h = if left == Arm::Heavy || right == Arm::Heavy {
                ht
            } else {
                t
            };
            let hy = y + ((ch_px - h_h) * 0.5).floor();
            let h_left = if left != Arm::None { x } else { v_min_x };
            let h_right = if right != Arm::None { x + cw } else { v_max_x };
            if (left != Arm::None || right != Arm::None) && h_right > h_left {
                Self::push_rect(instances, h_left, hy, h_right - h_left, h_h, color);
            }
        }

        true
    }

    pub fn push_glyph(
        &mut self,
        instances: &mut Vec<QuadInstance>,
        key: GlyphKey,
        cell_x: f32,
        cell_y: f32,
        color: [f32; 4],
    ) {
        let Some(glyph) = self.atlas.get_or_insert(key) else {
            return;
        };
        let [w, h] = glyph.size_px;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let [ox, oy] = glyph.offset_px;
        instances.push(QuadInstance {
            pos_px: [cell_x + ox, cell_y + oy],
            size_px: [w, h],
            uv_min: glyph.uv_min,
            uv_max: glyph.uv_max,
            color,
            flags: if glyph.is_color { 2 } else { 1 },
            _pad: [0; 3],
        });
    }

    pub fn push_text(
        &mut self,
        instances: &mut Vec<QuadInstance>,
        text: &str,
        pos: [f32; 2],
        bold: bool,
        italic: bool,
        color: [f32; 4],
    ) -> f32 {
        let cell_w = self.atlas.metrics().cell_w;
        let mut cursor_x = pos[0];
        let y = pos[1];
        for ch in text.chars() {
            self.push_glyph(instances, GlyphKey { ch, bold, italic }, cursor_x, y, color);
            cursor_x += cell_w;
        }
        cursor_x
    }

    pub fn render(
        &mut self,
        clear_rgba: [f64; 4],
        instances: &[QuadInstance],
    ) -> Result<(), wgpu::SurfaceStatus> {
        if self.atlas.take_needs_clear() {
            let zeros = vec![0u8; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize];
            write_atlas_region(
                &self.queue,
                &self.atlas_tex,
                0,
                0,
                ATLAS_SIZE,
                ATLAS_SIZE,
                &zeros,
            );
        }
        for upload in self.atlas.take_uploads() {
            if upload.width > 0 && upload.height > 0 {
                write_atlas_region(
                    &self.queue,
                    &self.atlas_tex,
                    upload.x,
                    upload.y,
                    upload.width,
                    upload.height,
                    &upload.rgba,
                );
            }
        }

        if instances.len() > self.instance_capacity {
            let new_cap = instances.len().next_power_of_two();
            self.instance_buf = create_instance_buffer(&self.device, new_cap);
            self.instance_capacity = new_cap;
        }
        if !instances.is_empty() {
            self.queue
                .write_buffer(&self.instance_buf, 0, bytemuck::cast_slice(instances));
        }

        let (frame, suboptimal) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
            wgpu::CurrentSurfaceTexture::Timeout => return Err(wgpu::SurfaceStatus::Timeout),
            wgpu::CurrentSurfaceTexture::Occluded => return Err(wgpu::SurfaceStatus::Occluded),
            wgpu::CurrentSurfaceTexture::Outdated => return Err(wgpu::SurfaceStatus::Outdated),
            wgpu::CurrentSurfaceTexture::Lost => return Err(wgpu::SurfaceStatus::Lost),
            wgpu::CurrentSurfaceTexture::Validation => return Err(wgpu::SurfaceStatus::Validation),
        };

        let [cr, cg, cb, ca] = clear_rgba;
        let clear_color = wgpu::Color {
            r: cr * ca,
            g: cg * ca,
            b: cb * ca,
            a: ca,
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bliq-encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bliq-render-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if !instances.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instance_buf.slice(..));
                pass.draw(0..6, 0..(instances.len() as u32));
            }
        }

        drop(view);
        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(frame);

        if suboptimal {
            self.surface.configure(&self.device, &self.config);
        }

        Ok(())
    }
}

fn create_instance_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
    let byte_size = (capacity.max(1) * std::mem::size_of::<QuadInstance>()) as u64;
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("bliq-instances"),
        size: byte_size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn write_uniforms(queue: &wgpu::Queue, buffer: &wgpu::Buffer, width_px: u32, height_px: u32) {
    let uniforms = Uniforms {
        screen_size_px: [width_px as f32, height_px as f32],
        _pad: [0.0; 2],
    };
    queue.write_buffer(buffer, 0, bytemuck::bytes_of(&uniforms));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    None,
    Light,
    Heavy,
    Double,
}

fn box_arms(ch: char) -> Option<(Arm, Arm, Arm, Arm)> {
    use Arm::{Double as D, Heavy as H, Light as L, None as N};
    Some(match ch {
        '─' => (N, L, N, L),
        '│' => (L, N, L, N),
        '┌' | '╭' => (N, L, L, N),
        '┐' | '╮' => (N, N, L, L),
        '└' | '╰' => (L, L, N, N),
        '┘' | '╯' => (L, N, N, L),
        '├' => (L, L, L, N),
        '┤' => (L, N, L, L),
        '┬' => (N, L, L, L),
        '┴' => (L, L, N, L),
        '┼' => (L, L, L, L),
        '╴' => (N, N, N, L),
        '╵' => (L, N, N, N),
        '╶' => (N, L, N, N),
        '╷' => (N, N, L, N),
        '━' => (N, H, N, H),
        '┃' => (H, N, H, N),
        '┏' => (N, H, H, N),
        '┓' => (N, N, H, H),
        '┗' => (H, H, N, N),
        '┛' => (H, N, N, H),
        '┣' => (H, H, H, N),
        '┫' => (H, N, H, H),
        '┳' => (N, H, H, H),
        '┻' => (H, H, N, H),
        '╋' => (H, H, H, H),
        '═' => (N, D, N, D),
        '║' => (D, N, D, N),
        '╔' => (N, D, D, N),
        '╗' => (N, N, D, D),
        '╚' => (D, D, N, N),
        '╝' => (D, N, N, D),
        '╠' => (D, D, D, N),
        '╣' => (D, N, D, D),
        '╦' => (N, D, D, D),
        '╩' => (D, D, N, D),
        '╬' => (D, D, D, D),
        '╒' => (N, D, L, N),
        '╓' => (N, L, D, N),
        '╕' => (N, N, L, D),
        '╖' => (N, N, D, L),
        '╘' => (L, D, N, N),
        '╙' => (D, L, N, N),
        '╛' => (L, N, N, D),
        '╜' => (D, N, N, L),
        '╞' => (L, D, L, N),
        '╟' => (D, L, D, N),
        '╡' => (L, N, L, D),
        '╢' => (D, N, D, L),
        '╤' => (N, D, L, D),
        '╥' => (N, L, D, L),
        '╧' => (L, D, N, D),
        '╨' => (D, L, N, L),
        '╪' => (L, D, L, D),
        '╫' => (D, L, D, L),
        _ => return None,
    })
}

fn write_atlas_region(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    rgba: &[u8],
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_struct_layouts_match_wgsl() {
        assert_eq!(std::mem::size_of::<QuadInstance>(), 64);
        assert_eq!(std::mem::size_of::<Uniforms>(), 16);
    }

    #[test]
    fn push_rect_appends_solid_instance() {
        let mut instances = Vec::new();
        GpuState::push_rect(&mut instances, 10.0, 20.0, 30.0, 40.0, [0.1, 0.2, 0.3, 0.4]);
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].pos_px, [10.0, 20.0]);
        assert_eq!(instances[0].size_px, [30.0, 40.0]);
        assert_eq!(instances[0].flags, 0);

        GpuState::push_pattern_rect(
            &mut instances,
            0.0,
            10.0,
            24.0,
            4.0,
            3.0,
            [1.0, 0.0, 0.0, 1.0],
            3,
        );
        assert_eq!(instances.len(), 2);
        assert_eq!(instances[1].uv_min, [0.0, 0.0]);
        assert_eq!(instances[1].uv_max, [3.0, 1.0]);
        assert_eq!(instances[1].flags, 3);
    }

    #[test]
    fn box_drawing_connects_full_cell_edges() {
        let cell = [100.0, 200.0, 18.0, 36.0];
        let color = [1.0, 1.0, 1.0, 1.0];

        let mut instances = Vec::new();
        assert!(!GpuState::push_box_drawing(
            &mut instances,
            'A',
            cell,
            2.0,
            color
        ));
        assert!(instances.is_empty());

        for ch in ['│', '║'] {
            instances.clear();
            assert!(GpuState::push_box_drawing(
                &mut instances,
                ch,
                cell,
                2.0,
                color
            ));
            assert!(!instances.is_empty());
            for inst in &instances {
                assert_eq!(inst.pos_px[1], cell[1]);
                assert_eq!(inst.pos_px[1] + inst.size_px[1], cell[1] + cell[3]);
            }
        }

        for ch in ['─', '═'] {
            instances.clear();
            assert!(GpuState::push_box_drawing(
                &mut instances,
                ch,
                cell,
                2.0,
                color
            ));
            assert!(!instances.is_empty());
            for inst in &instances {
                assert_eq!(inst.pos_px[0], cell[0]);
                assert_eq!(inst.pos_px[0] + inst.size_px[0], cell[0] + cell[2]);
            }
        }

        for ch in ['╔', '╟', '╬', '█'] {
            instances.clear();
            assert!(GpuState::push_box_drawing(
                &mut instances,
                ch,
                cell,
                2.0,
                color
            ));
            assert!(!instances.is_empty());
            for inst in &instances {
                assert!(inst.pos_px[0] >= cell[0]);
                assert!(inst.pos_px[1] >= cell[1]);
                assert!(inst.pos_px[0] + inst.size_px[0] <= cell[0] + cell[2]);
                assert!(inst.pos_px[1] + inst.size_px[1] <= cell[1] + cell[3]);
            }
        }
    }
}
