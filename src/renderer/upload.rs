use std::collections::VecDeque;

use crate::surface::{PixelChanges, PixelFormat, SurfaceData, MAX_BACKBUFFERS};
use windows::Win32::Foundation::RECT;

#[cfg(test)]
mod tests;

fn raw_format(format: PixelFormat) -> wgpu::TextureFormat {
    match format {
        PixelFormat::Indexed => wgpu::TextureFormat::R8Uint,
        PixelFormat::Rgb555 | PixelFormat::Rgb565 => wgpu::TextureFormat::R16Uint,
        PixelFormat::Xrgb => wgpu::TextureFormat::R32Uint,
    }
}

#[derive(Default)]
pub(super) struct UploadedPixels {
    version: Option<u64>,
    // Surface descriptors can expose writable pixels outside Lock/Unlock.
    snapshot: Vec<u8>,
}

impl UploadedPixels {
    pub(super) fn update(&mut self, surface: &mut SurfaceData) -> PixelChanges {
        let version = surface.pixel_version();
        let changes = surface.take_pixel_changes(self.version);
        self.version = version;
        if version.is_some() {
            return changes;
        }

        let pixels = surface.pixel_slice();
        if self.snapshot == pixels {
            return PixelChanges::Unchanged;
        }
        self.snapshot.clear();
        if self.snapshot.try_reserve_exact(pixels.len()).is_ok() {
            self.snapshot.extend_from_slice(pixels);
        }
        PixelChanges::Full
    }
}

struct RawPage {
    storage_id: u64,
    texture: wgpu::Texture,
    bindings: wgpu::BindGroup,
    pixels: UploadedPixels,
}

impl RawPage {
    fn upload(&mut self, queue: &wgpu::Queue, surface: &mut SurfaceData) -> bool {
        let rect = match self.pixels.update(surface) {
            PixelChanges::Unchanged => return false,
            PixelChanges::Rect(rect) => rect,
            PixelChanges::Full => RECT {
                left: 0,
                top: 0,
                right: surface.width as i32,
                bottom: surface.height as i32,
            },
        };
        let pitch = surface.pitch() as usize;
        let bpp = surface.pixel_format().bytes();
        let start = rect.top as usize * pitch + rect.left as usize * bpp;
        let end = (rect.bottom as usize - 1) * pitch + rect.right as usize * bpp;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d {
                    x: rect.left as u32,
                    y: rect.top as u32,
                    z: 0,
                },
                ..self.texture.as_image_copy()
            },
            &surface.pixel_slice()[start..end],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(surface.pitch()),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: (rect.right - rect.left) as u32,
                height: (rect.bottom - rect.top) as u32,
                depth_or_array_layers: 1,
            },
        );
        true
    }
}

pub(super) struct FrameTextures {
    layout: wgpu::BindGroupLayout,
    lut_texture: wgpu::Texture,
    lut_view: wgpu::TextureView,
    params: wgpu::Buffer,
    last_format: Option<PixelFormat>,
    last_lut: Option<[[u8; 4]; 256]>,
    // Least recently presented first. Only flip chains retain multiple pages.
    pages: VecDeque<RawPage>,
}

impl FrameTextures {
    pub(super) fn new(
        device: &wgpu::Device,
        pipeline: &wgpu::RenderPipeline,
        target_format: wgpu::TextureFormat,
    ) -> Self {
        let lut_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("DirectDraw palette/gamma LUT"),
            size: wgpu::Extent3d {
                width: 256,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // Match the target's transfer function to preserve exact game byte colors.
            format: if target_format.is_srgb() {
                wgpu::TextureFormat::Rgba8UnormSrgb
            } else {
                wgpu::TextureFormat::Rgba8Unorm
            },
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let lut_view = lut_texture.create_view(&Default::default());
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("DirectDraw present params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            layout: pipeline.get_bind_group_layout(0),
            lut_texture,
            lut_view,
            params,
            last_format: None,
            last_lut: None,
            pages: VecDeque::new(),
        }
    }

    fn new_page(
        &self,
        device: &wgpu::Device,
        size: wgpu::Extent3d,
        format: wgpu::TextureFormat,
        storage_id: u64,
    ) -> RawPage {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("DirectDraw raw primary pixels"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let raw_view = texture.create_view(&Default::default());
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("DirectDraw frame bindings"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&raw_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&self.lut_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.params.as_entire_binding(),
                },
            ],
        });
        RawPage {
            storage_id,
            texture,
            bindings,
            pixels: UploadedPixels::default(),
        }
    }

    fn select_page(&mut self, device: &wgpu::Device, surface: &SurfaceData) -> bool {
        let id = surface.storage_id();
        if self.pages.back().is_some_and(|p| p.storage_id == id) {
            return false;
        }
        let size = wgpu::Extent3d {
            width: surface.width,
            height: surface.height,
            depth_or_array_layers: 1,
        };
        let format = raw_format(surface.pixel_format());
        if self
            .pages
            .back()
            .is_some_and(|p| p.texture.size() != size || p.texture.format() != format)
        {
            self.pages.clear();
        }
        let limit = if surface.is_flippable() {
            MAX_BACKBUFFERS as usize + 1
        } else {
            1
        };
        while self.pages.len() > limit {
            self.pages.pop_front();
        }
        let page = if let Some(index) = self.pages.iter().position(|p| p.storage_id == id) {
            self.pages.remove(index).unwrap()
        } else if self.pages.len() == limit {
            let mut page = self.pages.pop_front().unwrap();
            page.storage_id = id;
            page.pixels = UploadedPixels::default();
            page
        } else {
            self.new_page(device, size, format, id)
        };
        self.pages.push_back(page);
        true
    }

    /// Stages changes and reports whether the filtered Original needs unpacking.
    pub(super) fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: &mut SurfaceData,
        lut: &[[u8; 4]; 256],
    ) -> bool {
        let format = surface.pixel_format();
        let format_changed = self.last_format != Some(format);
        if format_changed {
            queue.write_buffer(&self.params, 0, &(format as u32).to_le_bytes());
            self.last_format = Some(format);
        }
        let lut_changed = self.last_lut.as_ref() != Some(lut);
        if lut_changed {
            queue.write_texture(
                self.lut_texture.as_image_copy(),
                lut.as_flattened(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256 * 4),
                    rows_per_image: None,
                },
                self.lut_texture.size(),
            );
            self.last_lut = Some(*lut);
        }
        let page_changed = self.select_page(device, surface);
        let pixels_changed = self.pages.back_mut().unwrap().upload(queue, surface);
        format_changed || lut_changed || page_changed || pixels_changed
    }

    pub(super) fn bindings(&self) -> &wgpu::BindGroup {
        &self.pages.back().expect("uploaded primary page").bindings
    }
}
