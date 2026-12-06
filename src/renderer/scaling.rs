//! Built-in filtering for a resized DirectDraw viewport.

struct Source {
    unpack_view: wgpu::TextureView,
    bindings: wgpu::BindGroup,
}

pub(super) struct DefaultScaler {
    target_format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    bilinear: wgpu::RenderPipeline,
    cubic: wgpu::RenderPipeline,
    source: Option<Source>,
}

impl DefaultScaler {
    pub(super) fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("DirectDraw scaling inputs"),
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
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("DirectDraw scaling layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("DirectDraw scaling"),
            source: wgpu::ShaderSource::Wgsl(include_str!("scaling.wgsl").into()),
        });
        let pipeline = |entry_point| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry_point),
                layout: Some(&pipeline_layout),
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
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &[("SRGB_TARGET", f64::from(target_format.is_srgb()))],
                        ..Default::default()
                    },
                    targets: &[Some(target_format.into())],
                }),
                multiview: None,
                cache: None,
            })
        };
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("DirectDraw scaling sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default() // Clamp to the edge of the game surface.
        });
        Self {
            target_format,
            layout,
            sampler,
            bilinear: pipeline("bilinear"),
            cubic: pipeline("catmull_rom"),
            source: None,
        }
    }

    /// Returns the source-sized attachment when its decoded pixels need refreshing.
    pub(super) fn prepare_source(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        dirty: bool,
    ) -> Option<&wgpu::TextureView> {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let resize = self
            .source
            .as_ref()
            .is_none_or(|source| source.unpack_view.texture().size() != size);
        if resize {
            // Unpack with the same transfer function as the direct presenter. The
            // linear sampling view then exposes the resulting display-encoded bytes.
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("DirectDraw decoded frame"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.target_format.remove_srgb_suffix(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: if self.target_format.is_srgb() {
                    std::slice::from_ref(&self.target_format)
                } else {
                    &[]
                },
            });
            let unpack_view = texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.target_format),
                ..Default::default()
            });
            let sample_view = texture.create_view(&Default::default());
            let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("DirectDraw scaling source"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&sample_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.source = Some(Source {
                unpack_view,
                bindings,
            });
        }
        (dirty || resize).then(|| &self.source.as_ref().unwrap().unpack_view)
    }

    pub(super) fn render(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: (u32, u32, u32, u32),
        indexed: bool,
    ) {
        let source = self.source.as_ref().expect("scaling source prepared");
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("DirectDraw scaled presentation"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        let (x, y, w, h) = viewport;
        pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
        pass.set_pipeline(if indexed { &self.bilinear } else { &self.cubic });
        pass.set_bind_group(0, &source.bindings, &[]);
        pass.draw(0..3, 0..1);
    }
}
