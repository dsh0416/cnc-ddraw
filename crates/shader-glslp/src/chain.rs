//! `wgpu` multi-pass RetroArch `.glslp` / `.glsl` execution engine.
#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use crate::lut::load_png_rgba;
use crate::preset::{load_preset, FramebufferFormat, PassConfig, ShaderPreset, WrapMode};
use crate::translate::{
    compile_retroarch_glsl, CompiledPass, TextureBinding, TextureSemantic, UniformField,
    UniformSemantic, UniformType,
};

const QUAD_VERTEX_STRIDE: u64 = 48; // 3 x vec4<f32>

// Fullscreen quad in NDC with top-left UV=(0,0) matching DirectDraw scanline order.
#[rustfmt::skip]
const QUAD_VERTICES: [f32; 48] = [
    // VertexCoord            TexCoord              COLOR
    -1.0,  1.0, 0.0, 1.0,     0.0, 0.0, 0.0, 1.0,   1.0, 1.0, 1.0, 1.0,
     1.0,  1.0, 0.0, 1.0,     1.0, 0.0, 0.0, 1.0,   1.0, 1.0, 1.0, 1.0,
    -1.0, -1.0, 0.0, 1.0,     0.0, 1.0, 0.0, 1.0,   1.0, 1.0, 1.0, 1.0,
     1.0, -1.0, 0.0, 1.0,     1.0, 1.0, 0.0, 1.0,   1.0, 1.0, 1.0, 1.0,
];

const BLIT_WGSL: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) idx: u32) -> VsOut {
    let uv = vec2<f32>(f32((idx << 1u) & 2u), f32(idx & 2u));
    return VsOut(vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0), uv);
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_smp: sampler;

fn srgb_to_linear_channel(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

@fragment
fn fs_direct(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_smp, in.uv);
}

@fragment
fn fs_to_srgb_target(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(src_tex, src_smp, in.uv);
    return vec4<f32>(
        srgb_to_linear_channel(clamp(c.r, 0.0, 1.0)),
        srgb_to_linear_channel(clamp(c.g, 0.0, 1.0)),
        srgb_to_linear_channel(clamp(c.b, 0.0, 1.0)),
        c.a,
    );
}
"#;

struct LoadedLut {
    name: String,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    linear: bool,
    wrap_mode: WrapMode,
}

struct RenderTarget {
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
}

impl RenderTarget {
    fn new(
        device: &wgpu::Device,
        label: &str,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        Self {
            view,
            width: width.max(1),
            height: height.max(1),
            format,
        }
    }
}

struct CompiledGpuPass {
    config: PassConfig,
    renders_directly: bool,
    target_format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    uniform_fields: Vec<UniformField>,
    uniform_bytes: Vec<u8>,
    texture_bindings: Vec<TextureBinding>,
    bind_groups: VecDeque<PassBindings>,
}

struct PassBindings {
    views: Vec<wgpu::TextureView>,
    group: wgpu::BindGroup,
}

// Repeated frames can produce many combinations of historical inputs. Keep only
// a small working set instead of retaining every combination a preset has seen.
const MAX_BIND_GROUPS_PER_PASS: usize = 8;

pub struct FilterChain {
    passes: Vec<CompiledGpuPass>,
    alias_to_pass: HashMap<String, usize>,
    luts: Vec<LoadedLut>,
    quad_vb: wgpu::Buffer,
    samplers: HashMap<(bool, WrapMode), wgpu::Sampler>,
    clamp_to_border_supported: bool,
    originals: Vec<Arc<RenderTarget>>,
    current_original: usize,
    pass_targets: Vec<Option<RenderTarget>>,
    // Newest first. Repeated frames can reference the same unpacked image.
    history: VecDeque<Arc<RenderTarget>>,
    history_needed: usize,
    blit_pipeline: Option<wgpu::RenderPipeline>,
    blit_bgl: Option<wgpu::BindGroupLayout>,
    blit_group: Option<wgpu::BindGroup>,
    frame_count: u32,
}

impl FilterChain {
    pub fn load(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        preset_path: &Path,
        swapchain_format: wgpu::TextureFormat,
    ) -> Result<Self, String> {
        let preset = load_preset(preset_path)?;
        Self::from_preset(device, queue, preset, swapchain_format)
    }

    pub fn from_preset(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        preset: ShaderPreset,
        swapchain_format: wgpu::TextureFormat,
    ) -> Result<Self, String> {
        let clamp_to_border_supported = device
            .features()
            .contains(wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER);

        // Load external LUT images referenced by the preset.
        let mut luts = Vec::with_capacity(preset.luts.len());
        let lut_names: Vec<String> = preset.luts.iter().map(|l| l.name.clone()).collect();
        for lut_cfg in &preset.luts {
            let img = load_png_rgba(&lut_cfg.path)?;
            let size = wgpu::Extent3d {
                width: img.width,
                height: img.height,
                depth_or_array_layers: 1,
            };
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("RetroArch LUT {}", lut_cfg.name)),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            queue.write_texture(
                tex.as_image_copy(),
                &img.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(img.width * 4),
                    rows_per_image: None,
                },
                size,
            );
            let view = tex.create_view(&Default::default());
            luts.push(LoadedLut {
                name: lut_cfg.name.clone(),
                _texture: tex,
                view,
                linear: lut_cfg.linear,
                wrap_mode: lut_cfg.wrap_mode,
            });
        }

        // Compile each pass and construct its wgpu pipeline.
        let mut aliases: Vec<String> = Vec::new();
        let mut alias_to_pass: HashMap<String, usize> = HashMap::new();
        let mut passes: Vec<CompiledGpuPass> = Vec::with_capacity(preset.passes.len());
        let mut history_needed = 0usize;

        let pass_count = preset.passes.len();
        for (idx, pass_cfg) in preset.passes.into_iter().enumerate() {
            let is_last = idx + 1 == pass_count;
            let raw_src = std::fs::read_to_string(&pass_cfg.shader_path).map_err(|err| {
                format!(
                    "reading shader pass {} ({}): {err}",
                    idx,
                    pass_cfg.shader_path.display()
                )
            })?;
            let pass_dir = pass_cfg.shader_path.parent().unwrap_or(&preset.base_dir);

            let compiled = compile_retroarch_glsl(
                &raw_src,
                pass_dir,
                &aliases,
                &lut_names,
                &preset.parameters,
            )
            .map_err(|err| format!("pass {idx} ({}): {err}", pass_cfg.shader_path.display()))?;

            for tb in &compiled.texture_bindings {
                if let TextureSemantic::PrevFrame(k) = tb.semantic {
                    history_needed = history_needed.max(k + 1);
                }
            }

            // If swapchain is sRGB, route through an intermediate Rgba8Unorm FBO + blit shader
            // so RetroArch gamma-encoded shaders do not get double-gamma'd by the swapchain.
            let renders_directly =
                pass_cfg.renders_directly_to_viewport(is_last) && !swapchain_format.is_srgb();
            let target_format = if renders_directly {
                swapchain_format
            } else {
                fb_format_to_wgpu(pass_cfg.framebuffer_format)
            };

            let gpu_pass = build_gpu_pass(
                device,
                idx,
                pass_cfg,
                compiled,
                renders_directly,
                target_format,
            );

            if let Some(ref alias) = gpu_pass.config.alias {
                aliases.push(alias.clone());
                alias_to_pass.insert(alias.clone(), idx);
            }
            passes.push(gpu_pass);
        }

        let needs_blit = passes.last().is_some_and(|p| !p.renders_directly);
        let (blit_pipeline, blit_bgl) = if needs_blit {
            let (p, bgl) = create_blit_pipeline(device, swapchain_format);
            (Some(p), Some(bgl))
        } else {
            (None, None)
        };

        let quad_bytes: Vec<u8> = QUAD_VERTICES.iter().flat_map(|f| f.to_le_bytes()).collect();
        let quad_vb = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RetroArch fullscreen quad"),
            size: quad_bytes.len() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&quad_vb, 0, &quad_bytes);

        let pass_targets = (0..passes.len()).map(|_| None).collect();

        let mut chain = Self {
            passes,
            alias_to_pass,
            luts,
            quad_vb,
            samplers: HashMap::new(),
            clamp_to_border_supported,
            originals: Vec::new(),
            current_original: 0,
            pass_targets,
            history: VecDeque::new(),
            history_needed,
            blit_pipeline,
            blit_bgl,
            blit_group: None,
            frame_count: 0,
        };
        chain.prepare_samplers(device);
        Ok(chain)
    }

    /// Ensures the offscreen `Original` target matches the current DirectDraw logical frame size
    /// and returns its view for Pass 0 (raw pixel unpack).
    pub fn prepare_original_target(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> &wgpu::TextureView {
        self.prepare_original_if_changed(device, width, height, true)
            .expect("new input always needs an unpack target")
    }

    /// Returns a target to unpack changed input into. With unchanged input, the
    /// current Original remains available to the next render, including its history passes.
    pub fn prepare_original_if_changed(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        input_changed: bool,
    ) -> Option<&wgpu::TextureView> {
        if let Some(current) = self.originals.get(self.current_original) {
            if (width, height) != (current.width, current.height) {
                for pass in &mut self.passes {
                    pass.bind_groups.clear();
                }
                self.history.clear();
                self.originals.clear();
            } else if !input_changed {
                return None;
            }
        }
        // The pool owns one reference per image. Every other reference occupies
        // a history slot that must stay readable throughout this frame's passes.
        self.current_original = self
            .originals
            .iter()
            .position(|image| Arc::strong_count(image) == 1)
            .unwrap_or_else(|| {
                self.originals.push(Arc::new(RenderTarget::new(
                    device,
                    "RetroArch Original",
                    width,
                    height,
                    wgpu::TextureFormat::Rgba8Unorm,
                )));
                self.originals.len() - 1
            });
        Some(&self.originals[self.current_original].view)
    }

    /// Executes all shader passes from `Original` to the final swapchain view inside `viewport`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        swapchain_view: &wgpu::TextureView,
        viewport: (u32, u32, u32, u32),
    ) {
        let Some(original) = self.originals.get(self.current_original) else {
            return;
        };
        let (orig_w, orig_h) = (original.width, original.height);
        let (vx, vy, vw, vh) = viewport;
        let max_dim = device.limits().max_texture_dimension_2d;

        // 1. Compute and allocate/resize all intermediate pass targets.
        let pass_count = self.passes.len();
        let mut pass_sizes: Vec<(u32, u32)> = Vec::with_capacity(pass_count);
        let mut prev_w = orig_w;
        let mut prev_h = orig_h;
        let mut resized_target = false;
        for (idx, pass) in self.passes.iter().enumerate() {
            let is_last = idx + 1 == pass_count;
            let (out_w, out_h) = if pass.renders_directly {
                (vw.max(1), vh.max(1))
            } else {
                pass.config
                    .output_size(is_last, prev_w, prev_h, vw.max(1), vh.max(1), max_dim)
            };
            pass_sizes.push((out_w, out_h));
            if !pass.renders_directly {
                let needs_alloc = self.pass_targets[idx].as_ref().is_none_or(|t| {
                    t.width != out_w || t.height != out_h || t.format != pass.target_format
                });
                if needs_alloc {
                    resized_target = true;
                    if is_last {
                        self.blit_group = None;
                    }
                    self.pass_targets[idx] = Some(RenderTarget::new(
                        device,
                        &format!("RetroArch Pass {idx} FBO"),
                        out_w,
                        out_h,
                        pass.target_format,
                    ));
                }
            } else {
                self.pass_targets[idx] = None;
            }
            prev_w = out_w;
            prev_h = out_h;
        }
        if resized_target {
            for pass in &mut self.passes {
                pass.bind_groups.clear();
            }
        }

        // 2. Execute each pass in order.
        let frame_count = self.frame_count;
        for idx in 0..pass_count {
            let (src_w, src_h) = if idx == 0 {
                (orig_w, orig_h)
            } else {
                pass_sizes[idx - 1]
            };
            let (out_w, out_h) = pass_sizes[idx];

            // Fill per-pass uniform buffer.
            {
                let pass = &mut self.passes[idx];
                let fc = match pass.config.frame_count_mod {
                    Some(m) if m > 0 => frame_count % m,
                    _ => frame_count,
                };
                pass.uniform_bytes.fill(0);
                for field in &pass.uniform_fields {
                    write_uniform_field(
                        &mut pass.uniform_bytes,
                        field,
                        idx,
                        (src_w, src_h),
                        (out_w, out_h),
                        (orig_w, orig_h),
                        &pass_sizes,
                        &self.alias_to_pass,
                        fc,
                    );
                }
                queue.write_buffer(&pass.uniform_buffer, 0, &pass.uniform_bytes);
            }

            let group_idx = self.prepare_pass_bindings(device, idx);
            let pass = &self.passes[idx];

            let target_view = if pass.renders_directly {
                swapchain_view
            } else {
                &self.pass_targets[idx]
                    .as_ref()
                    .expect("intermediate FBO allocated")
                    .view
            };

            let clear_op = if pass.renders_directly {
                wgpu::LoadOp::Clear(wgpu::Color::BLACK)
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };

            {
                let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(&format!("RetroArch Pass {idx}")),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: clear_op,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                if pass.renders_directly {
                    rpass.set_viewport(vx as f32, vy as f32, vw as f32, vh as f32, 0.0, 1.0);
                }
                rpass.set_pipeline(&pass.pipeline);
                rpass.set_bind_group(0, &pass.bind_groups[group_idx].group, &[]);
                rpass.set_vertex_buffer(0, self.quad_vb.slice(..));
                rpass.draw(0..4, 0..1);
            }
        }

        // 3. If the last pass rendered into an intermediate FBO, blit it into the swapchain viewport.
        if let (Some(blit_pipeline), Some(blit_bgl)) = (&self.blit_pipeline, &self.blit_bgl) {
            let last_idx = pass_count - 1;
            let last_target = self.pass_targets[last_idx]
                .as_ref()
                .expect("last FBO allocated for blit");
            let blit_bg = self.blit_group.get_or_insert_with(|| {
                let linear = self.passes[last_idx].config.filter_linear.unwrap_or(false);
                let sampler = &self.samplers[&(linear, WrapMode::ClampToEdge)];
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("RetroArch final blit BindGroup"),
                    layout: blit_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&last_target.view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(sampler),
                        },
                    ],
                })
            });
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("RetroArch final viewport blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: swapchain_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            rpass.set_viewport(vx as f32, vy as f32, vw as f32, vh as f32, 0.0, 1.0);
            rpass.set_pipeline(blit_pipeline);
            rpass.set_bind_group(0, &*blit_bg, &[]);
            rpass.draw(0..3, 0..1);
        }

        // Advance history even when the input repeats: PrevNTexture counts presented frames.
        if self.history_needed > 0 {
            if self.history.len() == self.history_needed {
                self.history.pop_back();
            }
            self.history
                .push_front(self.originals[self.current_original].clone());
        }

        self.frame_count = self.frame_count.wrapping_add(1);
    }

    fn prepare_pass_bindings(&mut self, device: &wgpu::Device, idx: usize) -> usize {
        let pass = &self.passes[idx];
        let linear = pass.config.filter_linear.unwrap_or(false);
        let wrap = pass.config.wrap_mode;
        // Uniform buffers and per-binding sampler settings are fixed at preset load.
        // Compare the actual views so rotations and partial history during warm-up
        // select the correct group even when several history ages share one image.
        if let Some(hit) = pass.bind_groups.iter().position(|cached| {
            cached
                .views
                .iter()
                .zip(&pass.texture_bindings)
                .all(|(view, binding)| {
                    view == self
                        .resolve_texture_and_sampler(idx, &binding.semantic, linear, wrap)
                        .0
                })
        }) {
            return hit;
        }
        let mut views = Vec::with_capacity(pass.texture_bindings.len());
        let mut entries = Vec::with_capacity(1 + pass.texture_bindings.len() * 2);
        entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: pass.uniform_buffer.as_entire_binding(),
        });
        for binding in &pass.texture_bindings {
            let (view, key) =
                self.resolve_texture_and_sampler(idx, &binding.semantic, linear, wrap);
            views.push(view.clone());
            entries.push(wgpu::BindGroupEntry {
                binding: binding.tex_binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: binding.smp_binding,
                resource: wgpu::BindingResource::Sampler(&self.samplers[&key]),
            });
        }
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(&format!("RetroArch Pass {idx} BindGroup")),
            layout: &pass.bind_group_layout,
            entries: &entries,
        });
        let cached = &mut self.passes[idx].bind_groups;
        if cached.len() == MAX_BIND_GROUPS_PER_PASS {
            cached.pop_front();
        }
        cached.push_back(PassBindings { views, group });
        cached.len() - 1
    }

    fn prepare_samplers(&mut self, device: &wgpu::Device) {
        let mut sampler_keys = Vec::new();
        for pass in &self.passes {
            sampler_keys.push((
                pass.config.filter_linear.unwrap_or(false),
                pass.config.wrap_mode,
            ));
        }
        for lut in &self.luts {
            sampler_keys.push((lut.linear, lut.wrap_mode));
        }
        if let Some(last) = self.passes.last() {
            sampler_keys.push((
                last.config.filter_linear.unwrap_or(false),
                WrapMode::ClampToEdge,
            ));
        }
        for (linear, wrap) in sampler_keys {
            self.ensure_sampler(device, linear, wrap);
        }
    }

    fn ensure_sampler(&mut self, device: &wgpu::Device, linear: bool, wrap: WrapMode) {
        self.samplers.entry((linear, wrap)).or_insert_with(|| {
            let filter = if linear {
                wgpu::FilterMode::Linear
            } else {
                wgpu::FilterMode::Nearest
            };
            let (address_mode, border_color) = match wrap {
                WrapMode::ClampToBorder if self.clamp_to_border_supported => (
                    wgpu::AddressMode::ClampToBorder,
                    Some(wgpu::SamplerBorderColor::TransparentBlack),
                ),
                WrapMode::ClampToBorder | WrapMode::ClampToEdge => {
                    (wgpu::AddressMode::ClampToEdge, None)
                }
                WrapMode::Repeat => (wgpu::AddressMode::Repeat, None),
                WrapMode::MirroredRepeat => (wgpu::AddressMode::MirrorRepeat, None),
            };
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("RetroArch sampler"),
                address_mode_u: address_mode,
                address_mode_v: address_mode,
                address_mode_w: address_mode,
                mag_filter: filter,
                min_filter: filter,
                mipmap_filter: wgpu::FilterMode::Nearest,
                border_color,
                ..Default::default()
            })
        });
    }

    fn resolve_texture_and_sampler<'a>(
        &'a self,
        pass_idx: usize,
        semantic: &TextureSemantic,
        default_linear: bool,
        default_wrap: WrapMode,
    ) -> (&'a wgpu::TextureView, (bool, WrapMode)) {
        let orig_view = &self.originals[self.current_original].view;
        match semantic {
            TextureSemantic::Source => {
                if pass_idx == 0 {
                    (orig_view, (default_linear, default_wrap))
                } else if let Some(prev) = self.pass_targets[pass_idx - 1].as_ref() {
                    (&prev.view, (default_linear, default_wrap))
                } else {
                    (orig_view, (default_linear, default_wrap))
                }
            }
            TextureSemantic::Original => (orig_view, (default_linear, default_wrap)),
            TextureSemantic::PassOutput(k) => {
                if *k < pass_idx {
                    if let Some(t) = self.pass_targets[*k].as_ref() {
                        return (&t.view, (default_linear, default_wrap));
                    }
                }
                (orig_view, (default_linear, default_wrap))
            }
            TextureSemantic::PassPrev(n) => {
                if *n <= pass_idx {
                    if let Some(t) = self.pass_targets[pass_idx - *n].as_ref() {
                        return (&t.view, (default_linear, default_wrap));
                    }
                }
                (orig_view, (default_linear, default_wrap))
            }
            TextureSemantic::Alias(name) => {
                if let Some(&k) = self.alias_to_pass.get(name) {
                    if k < pass_idx {
                        if let Some(t) = self.pass_targets[k].as_ref() {
                            return (&t.view, (default_linear, default_wrap));
                        }
                    }
                }
                (orig_view, (default_linear, default_wrap))
            }
            TextureSemantic::PrevFrame(age) => {
                let prev = self.history.get(*age).or_else(|| self.history.back());
                (
                    prev.map_or(orig_view, |t| &t.view),
                    (default_linear, default_wrap),
                )
            }
            TextureSemantic::Lut(name) => {
                if let Some(lut) = self
                    .luts
                    .iter()
                    .find(|l| l.name == *name || l.name.eq_ignore_ascii_case(name))
                {
                    (&lut.view, (lut.linear, lut.wrap_mode))
                } else {
                    (orig_view, (default_linear, default_wrap))
                }
            }
        }
    }
}

fn fb_format_to_wgpu(fmt: FramebufferFormat) -> wgpu::TextureFormat {
    match fmt {
        FramebufferFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        FramebufferFormat::Rgba8UnormSrgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        FramebufferFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
    }
}

fn build_gpu_pass(
    device: &wgpu::Device,
    idx: usize,
    config: PassConfig,
    compiled: CompiledPass,
    renders_directly: bool,
    target_format: wgpu::TextureFormat,
) -> CompiledGpuPass {
    let mut bgl_entries: Vec<wgpu::BindGroupLayoutEntry> =
        Vec::with_capacity(1 + compiled.texture_bindings.len() * 2);
    bgl_entries.push(wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    });
    for tb in &compiled.texture_bindings {
        bgl_entries.push(wgpu::BindGroupLayoutEntry {
            binding: tb.tex_binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
        bgl_entries.push(wgpu::BindGroupLayoutEntry {
            binding: tb.smp_binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
    }

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(&format!("RetroArch Pass {idx} BGL")),
        entries: &bgl_entries,
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(&format!("RetroArch Pass {idx} PipelineLayout")),
        bind_group_layouts: &[&bind_group_layout],
        push_constant_ranges: &[],
    });

    // Match vertex attributes to the exact locations declared by this pass's vertex shader.
    let vertex_attrs = collect_vertex_attributes(&compiled.vertex_module);

    let vs_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(&format!("RetroArch Pass {idx} VS")),
        source: wgpu::ShaderSource::Naga(Cow::Owned(compiled.vertex_module)),
    });
    let fs_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(&format!("RetroArch Pass {idx} FS")),
        source: wgpu::ShaderSource::Naga(Cow::Owned(compiled.fragment_module)),
    });

    let vertex_buffers = if vertex_attrs.is_empty() {
        Vec::new()
    } else {
        vec![wgpu::VertexBufferLayout {
            array_stride: QUAD_VERTEX_STRIDE,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &vertex_attrs,
        }]
    };

    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(&format!("RetroArch Pass {idx} Pipeline")),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &vs_module,
            entry_point: Some("main"),
            buffers: &vertex_buffers,
            compilation_options: Default::default(),
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &fs_module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            targets: &[Some(target_format.into())],
        }),
        multiview: None,
        cache: None,
    });

    let uniform_size = compiled.uniform_size.max(16);
    let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(&format!("RetroArch Pass {idx} UBO")),
        size: uniform_size as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    CompiledGpuPass {
        config,
        renders_directly,
        target_format,
        pipeline,
        bind_group_layout,
        uniform_buffer,
        uniform_fields: compiled.uniform_fields,
        uniform_bytes: vec![0u8; uniform_size],
        texture_bindings: compiled.texture_bindings,
        bind_groups: VecDeque::new(),
    }
}

fn collect_vertex_attributes(module: &naga::Module) -> Vec<wgpu::VertexAttribute> {
    let mut attrs = Vec::new();
    let Some(ep) = module.entry_points.first() else {
        return attrs;
    };
    for arg in &ep.function.arguments {
        let Some(naga::Binding::Location { location, .. }) = arg.binding else {
            continue;
        };
        let offset = match location {
            0 => 0,
            1 => 16,
            2 => 32,
            _ => 0,
        };
        let format = match module.types[arg.ty].inner {
            naga::TypeInner::Vector {
                size: naga::VectorSize::Bi,
                ..
            } => wgpu::VertexFormat::Float32x2,
            naga::TypeInner::Vector {
                size: naga::VectorSize::Tri,
                ..
            } => wgpu::VertexFormat::Float32x3,
            _ => wgpu::VertexFormat::Float32x4,
        };
        attrs.push(wgpu::VertexAttribute {
            format,
            offset,
            shader_location: location,
        });
    }
    attrs
}

fn create_blit_pipeline(
    device: &wgpu::Device,
    swapchain_format: wgpu::TextureFormat,
) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("RetroArch final blit"),
        source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
    });
    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("RetroArch final blit BGL"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("RetroArch final blit layout"),
        bind_group_layouts: &[&bgl],
        push_constant_ranges: &[],
    });
    let entry_point = if swapchain_format.is_srgb() {
        "fs_to_srgb_target"
    } else {
        "fs_direct"
    };
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("RetroArch final blit pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some(entry_point),
            compilation_options: Default::default(),
            targets: &[Some(swapchain_format.into())],
        }),
        multiview: None,
        cache: None,
    });
    (pipeline, bgl)
}

#[allow(clippy::too_many_arguments)]
fn write_uniform_field(
    buf: &mut [u8],
    field: &UniformField,
    pass_idx: usize,
    src_size: (u32, u32),
    out_size: (u32, u32),
    orig_size: (u32, u32),
    pass_sizes: &[(u32, u32)],
    alias_to_pass: &HashMap<String, usize>,
    frame_count: u32,
) {
    let off = field.offset;
    match &field.semantic {
        UniformSemantic::MvpMatrix => {
            #[rustfmt::skip]
            let identity: [f32; 16] = [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ];
            write_f32s(buf, off, &identity);
        }
        UniformSemantic::TextureSize | UniformSemantic::InputSize => {
            write_size_field(buf, off, field.ty, src_size);
        }
        UniformSemantic::OutputSize => {
            write_size_field(buf, off, field.ty, out_size);
        }
        UniformSemantic::OrigTextureSize
        | UniformSemantic::OrigInputSize
        | UniformSemantic::PrevTextureSize(_)
        | UniformSemantic::PrevInputSize(_) => {
            write_size_field(buf, off, field.ty, orig_size);
        }
        UniformSemantic::PassTextureSize(k) | UniformSemantic::PassInputSize(k) => {
            let sz = if *k < pass_idx {
                pass_sizes.get(*k).copied().unwrap_or(orig_size)
            } else {
                orig_size
            };
            write_size_field(buf, off, field.ty, sz);
        }
        UniformSemantic::PassPrevTextureSize(n) | UniformSemantic::PassPrevInputSize(n) => {
            let sz = if *n <= pass_idx {
                pass_sizes.get(pass_idx - *n).copied().unwrap_or(orig_size)
            } else {
                orig_size
            };
            write_size_field(buf, off, field.ty, sz);
        }
        UniformSemantic::AliasTextureSize(alias) | UniformSemantic::AliasInputSize(alias) => {
            let sz = alias_to_pass
                .get(alias)
                .filter(|&&k| k < pass_idx)
                .and_then(|&k| pass_sizes.get(k).copied())
                .unwrap_or(orig_size);
            write_size_field(buf, off, field.ty, sz);
        }
        UniformSemantic::FrameCount => match field.ty {
            UniformType::Float => write_f32s(buf, off, &[frame_count as f32]),
            UniformType::Int => write_bytes(buf, off, &(frame_count as i32).to_le_bytes()),
            UniformType::Uint => write_bytes(buf, off, &frame_count.to_le_bytes()),
            _ => {}
        },
        UniformSemantic::FrameDirection => match field.ty {
            UniformType::Float => write_f32s(buf, off, &[1.0]),
            UniformType::Int => write_bytes(buf, off, &1i32.to_le_bytes()),
            UniformType::Uint => write_bytes(buf, off, &1u32.to_le_bytes()),
            _ => {}
        },
        UniformSemantic::Parameter(_) => match field.ty {
            UniformType::Float => write_f32s(buf, off, &[field.default_param]),
            UniformType::Int => write_bytes(buf, off, &(field.default_param as i32).to_le_bytes()),
            UniformType::Uint => write_bytes(
                buf,
                off,
                &(field.default_param.max(0.0) as u32).to_le_bytes(),
            ),
            _ => {}
        },
        UniformSemantic::Unknown => {}
    }
}

fn write_size_field(buf: &mut [u8], off: usize, ty: UniformType, (w, h): (u32, u32)) {
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    match ty {
        UniformType::Vec2 => write_f32s(buf, off, &[wf, hf]),
        UniformType::Vec4 => write_f32s(buf, off, &[wf, hf, 1.0 / wf, 1.0 / hf]),
        UniformType::IVec2 => {
            write_bytes(buf, off, &(w as i32).to_le_bytes());
            write_bytes(buf, off + 4, &(h as i32).to_le_bytes());
        }
        UniformType::UVec2 => {
            write_bytes(buf, off, &w.to_le_bytes());
            write_bytes(buf, off + 4, &h.to_le_bytes());
        }
        _ => {}
    }
}

fn write_f32s(buf: &mut [u8], off: usize, vals: &[f32]) {
    for (i, v) in vals.iter().enumerate() {
        write_bytes(buf, off + i * 4, &v.to_le_bytes());
    }
}

fn write_bytes(buf: &mut [u8], off: usize, bytes: &[u8]) {
    if off + bytes.len() <= buf.len() {
        buf[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: None,
            ..Default::default()
        }))
        .ok()?;
        // Headless CI runners (e.g. windows-2022) only expose the software WARP adapter,
        // whose older D3D12 driver loses the device during texture readback.
        if adapter.get_info().device_type == wgpu::DeviceType::Cpu
            && std::env::var_os("CI").is_some()
        {
            return None;
        }
        let mut features = wgpu::Features::empty();
        if adapter
            .features()
            .contains(wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER)
        {
            features |= wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER;
        }
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("shader test device"),
            required_features: features,
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .ok()
    }

    fn readback_pixel(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture) -> [u8; 4] {
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range();
        let px = [data[0], data[1], data[2], data[3]];
        drop(data);
        staging.unmap();
        px
    }

    #[test]
    fn multipass_glslp_with_lut_alias_history_and_params_renders_on_gpu() {
        let Some((device, queue)) = test_device() else {
            eprintln!("Skipping filter-chain readback: no supported GPU test device");
            return;
        };

        let tmp = std::env::temp_dir().join(format!("cnc_ddraw_glslp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Write a 1x1 PNG LUT with green tint (128, 255, 255, 255).
        let lut_path = tmp.join("tint.png");
        {
            let file = std::fs::File::create(&lut_path).unwrap();
            let mut enc = png::Encoder::new(file, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[128, 255, 255, 255]).unwrap();
        }

        // Pass 0: multiplies red channel by overridden parameter BOOST and exercises multi-line macro
        // + helper function + PrevTexture history.
        let pass0 = r#"
#pragma parameter BOOST "Red Boost" 1.0 0.0 4.0 0.1
#define FETCH(img, c) texture2D(img, c)

#if defined(VERTEX)
attribute vec4 VertexCoord;
attribute vec4 TexCoord;
uniform mat4 MVPMatrix;
varying vec2 v_uv;
void main() {
    gl_Position = MVPMatrix * VertexCoord;
    v_uv = TexCoord.xy;
}
#elif defined(FRAGMENT)
uniform sampler2D Texture;
uniform sampler2D PrevTexture;
uniform sampler2D Prev1Texture;
uniform float BOOST;
varying vec2 v_uv;

vec4 read_it(sampler2D s, vec2 uv) {
    return FETCH(
        s,
        uv
    );
}

void main() {
    vec4 cur = read_it(Texture, v_uv);
    vec4 prev = texture2D(PrevTexture, v_uv);
    gl_FragColor = vec4(cur.r * BOOST, texture2D(Prev1Texture, v_uv).g, prev.b, 1.0);
}
#endif
"#;
        std::fs::write(tmp.join("pass0.glsl"), pass0).unwrap();

        // Pass 1: combines Pass 0 via alias `BoostedTexture` and external PNG LUT `TintLUT`.
        let pass1 = r#"
#if defined(VERTEX)
in vec4 VertexCoord;
in vec4 TexCoord;
uniform mat4 MVPMatrix;
out vec2 uv;
void main() {
    gl_Position = MVPMatrix * VertexCoord;
    uv = TexCoord.xy;
}
#elif defined(FRAGMENT)
uniform sampler2D BoostedTexture;
uniform sampler2D TintLUT;
uniform int FrameCount;
in vec2 uv;
out vec4 FragColor;
void main() {
    vec4 c = texture(BoostedTexture, uv);
    vec4 lut = texture(TintLUT, uv);
    FragColor = vec4(c.rgb * lut.rgb, 1.0 - float(FrameCount) / 16.0);
}
#endif
"#;
        std::fs::write(tmp.join("pass1.glsl"), pass1).unwrap();

        let preset_txt = r#"
shaders = 2
shader0 = "pass0.glsl"
alias0 = "Boosted"
filter_linear0 = false
scale_type0 = source
scale0 = 2.0
float_framebuffer0 = true

shader1 = "pass1.glsl"
filter_linear1 = true
scale_type1 = viewport
scale1 = 1.0

textures = "TintLUT"
TintLUT = "tint.png"
TintLUT_linear = false

parameters = "BOOST"
BOOST = "2.0"
"#;
        let preset_path = tmp.join("test.glslp");
        std::fs::write(&preset_path, preset_txt).unwrap();

        // Test both direct non-sRGB target and sRGB target (which exercises the blit path).
        for fmt in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let mut chain =
                FilterChain::load(&device, &queue, &preset_path, fmt).expect("load FilterChain");
            let out_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("test out"),
                size: wgpu::Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: fmt,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let out_view = out_tex.create_view(&Default::default());

            // Red uses current * BOOST * LUT (~current), green uses Prev1 and blue uses Prev.
            // Unchanged frames advance both previous-frame ages and the FrameCount uniform.
            let frames = [
                (2, false, Some(32), [32, 32, 32]),
                (2, false, None, [32, 32, 32]),
                (2, true, Some(64), [64, 32, 32]),
                (2, true, Some(96), [96, 32, 64]),
                (2, false, None, [96, 64, 96]),
                (2, true, Some(16), [16, 96, 96]),
                (2, false, None, [16, 96, 16]),
                (3, false, Some(48), [48, 48, 48]), // Resize resets history and forces unpack.
            ];
            let mut stable_pass_group = None;
            let mut stable_blit_group = None;
            for (frame_number, (size, changed, fill, expected)) in frames.into_iter().enumerate() {
                let mut enc = device.create_command_encoder(&Default::default());
                let target = chain.prepare_original_if_changed(&device, size, size, changed);
                assert_eq!(target.is_some(), fill.is_some());
                if let (Some(orig), Some(gray)) = (target, fill) {
                    let gray = f64::from(gray) / 255.0;
                    let _rpass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("fill original"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: orig,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: gray,
                                    g: gray,
                                    b: gray,
                                    a: 1.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        ..Default::default()
                    });
                }
                chain.render(&device, &queue, &mut enc, &out_view, (0, 0, 4, 4));
                queue.submit([enc.finish()]);
                if size == 2 {
                    let group = &chain.passes[1].bind_groups[0].group;
                    assert_eq!(
                        group,
                        stable_pass_group.get_or_insert_with(|| group.clone())
                    );
                    assert_eq!(chain.passes[1].bind_groups.len(), 1);
                }
                if let Some(blit) = &chain.blit_group {
                    assert_eq!(blit, stable_blit_group.get_or_insert_with(|| blit.clone()));
                }
                let alpha = ((1.0 - frame_number as f32 / 16.0) * 255.0).round() as u8;
                let expected = [expected[0], expected[1], expected[2], alpha];
                let actual = readback_pixel(&device, &queue, &out_tex);
                assert!(
                    actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
                    "frame {frame_number}, {fmt:?}: expected {expected:?}, got {actual:?}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
