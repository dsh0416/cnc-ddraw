use super::{create_present_pipeline, scaling::DefaultScaler, FrameTextures};
use crate::draw::DisplayShared;
use crate::surface::{self, PixelFormat};
use windows::Win32::Graphics::DirectDraw::*;

pub(super) fn gpu_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default().with_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
        eprintln!("Skipping texture readback: no GPU adapter");
        return None;
    };
    let info = adapter.get_info();
    if info.device_type == wgpu::DeviceType::Cpu
        && info.backend == wgpu::Backend::Dx12
        && std::env::var_os("CI").is_some()
    {
        // The older WARP driver on Windows CI loses its device during texture readback.
        eprintln!("Skipping texture readback on CI WARP adapter");
        return None;
    }
    eprintln!("Texture readback on {:?} ({})", info.backend, info.name);
    Some(
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits::downlevel_defaults(),
            ..Default::default()
        }))
        .unwrap(),
    )
}

pub(super) fn draw_frame(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bindings: &wgpu::BindGroup,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: Default::default(),
        })],
        ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bindings, &[]);
    pass.draw(0..3, 0..1);
}

pub(super) fn read_pixels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
    draw: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::TextureView),
) -> Vec<[u8; 4]> {
    let output = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test frame"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let row_pitch = (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("frame readback"),
        size: u64::from(row_pitch * size.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    draw(&mut encoder, &output.create_view(&Default::default()));
    encoder.copy_texture_to_buffer(
        output.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(row_pitch),
                ..Default::default()
            },
        },
        size,
    );
    queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    rx.recv().unwrap().unwrap();
    let mapped = slice.get_mapped_range();
    let mut pixels = Vec::new();
    for row in mapped.chunks_exact(row_pitch as usize) {
        pixels.extend_from_slice(row[..size.width as usize * 4].as_chunks::<4>().0);
    }
    pixels
}

const SOURCE: wgpu::Extent3d = wgpu::Extent3d {
    width: 7,
    height: 6,
    depth_or_array_layers: 1,
};
const SCALED: wgpu::Extent3d = wgpu::Extent3d {
    width: 19,
    height: 17,
    depth_or_array_layers: 1,
};

fn pattern_color(i: usize) -> [u8; 4] {
    [
        (37 * i + 23) as u8,
        (83 * i + 47) as u8,
        (11 * i * i + 89) as u8,
        255,
    ]
}

fn pattern_surface(format: PixelFormat) -> (std::sync::Arc<surface::SurfaceSlot>, Vec<[u8; 4]>) {
    let mut packed = Vec::new();
    let mut native = Vec::new();
    for y in 0..SOURCE.height {
        for x in 0..SOURCE.width {
            let index = (17 * x + 53 * y + 13 * x * y + 31) as u8;
            let [r, g, b, a] = pattern_color(index as usize);
            let color = match format {
                PixelFormat::Indexed => {
                    packed.push(index);
                    [r, g, b, a]
                }
                PixelFormat::Xrgb => {
                    packed.extend([b, g, r, 0]);
                    [r, g, b, a]
                }
                PixelFormat::Rgb555 | PixelFormat::Rgb565 => {
                    let green_bits = if format == PixelFormat::Rgb565 { 6 } else { 5 };
                    let (r, g, b) = (
                        u16::from(r >> 3),
                        u16::from(g >> (8 - green_bits)),
                        u16::from(b >> 3),
                    );
                    let word = r << (5 + green_bits) | g << 5 | b;
                    packed.extend(word.to_le_bytes());
                    [
                        (r * 255 / 31) as u8,
                        (g * 255 / ((1 << green_bits) - 1)) as u8,
                        (b * 255 / 31) as u8,
                        a,
                    ]
                }
            };
            native.push(color);
        }
    }
    let bpp = (format.bytes() * 8) as u32;
    let display = DisplayShared::new(SOURCE.width, SOURCE.height, bpp);
    let mut desc = DDSURFACEDESC {
        dwSize: size_of::<DDSURFACEDESC>() as u32,
        dwFlags: (DDSD_CAPS | DDSD_PITCH | DDSD_PIXELFORMAT | DDSD_LPSURFACE) as u32,
        ddsCaps: DDSCAPS {
            dwCaps: DDSCAPS_PRIMARYSURFACE as u32,
        },
        ddpfPixelFormat: surface::pixel_format(bpp).unwrap(),
        lpSurface: packed.as_mut_ptr().cast(),
        ..Default::default()
    };
    desc.Anonymous1.lPitch = (SOURCE.width as usize * format.bytes()) as i32;
    if format == PixelFormat::Rgb555 {
        desc.ddpfPixelFormat.Anonymous2.dwRBitMask = 0x7c00;
        desc.ddpfPixelFormat.Anonymous3.dwGBitMask = 0x03e0;
    }
    // SAFETY: The descriptor points to all six packed rows for the duration of import.
    let _surface = unsafe { surface::create_surface(display.clone(), &desc) }.unwrap();
    let slot = display.primary_slot().unwrap();
    (slot, native)
}

#[test]
fn default_scaling_preserves_native_pixels_and_matches_classic_filters() {
    let Some((device, queue)) = gpu_device() else {
        return;
    };
    for format in [
        PixelFormat::Indexed,
        PixelFormat::Rgb555,
        PixelFormat::Rgb565,
        PixelFormat::Xrgb,
    ] {
        let (slot, native) = pattern_surface(format);
        let lut = if format == PixelFormat::Indexed {
            std::array::from_fn(pattern_color)
        } else {
            std::array::from_fn(|i| [i as u8, i as u8, i as u8, 255])
        };

        // Interior samples read from the classic D3D9 shaders with this exact input and viewport.
        // 16-bit hardware UNORM expansion and the integer unpacker can differ by one byte.
        let expected = match format {
            PixelFormat::Indexed => [[74, 130, 88], [181, 48, 76], [175, 87, 133]],
            PixelFormat::Rgb555 | PixelFormat::Rgb565 => {
                [[45, 131, 70], [194, 18, 61], [193, 87, 136]]
            }
            PixelFormat::Xrgb => [[47, 130, 71], [193, 19, 64], [191, 87, 137]],
        };
        for target in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let native_pipeline = create_present_pipeline(&device, target);
            let mut native_frame = FrameTextures::new(&device, &native_pipeline, target);
            native_frame.upload(&device, &queue, &mut slot.lock(), &lut);
            let actual = read_pixels(&device, &queue, SOURCE, target, |encoder, output| {
                draw_frame(encoder, output, &native_pipeline, native_frame.bindings());
            });
            assert_eq!(actual, native, "{format:?}, {target:?}, native");

            let mut scaler = DefaultScaler::new(&device, target);
            let scaled = read_pixels(&device, &queue, SCALED, target, |encoder, output| {
                let source = scaler
                    .prepare_source(&device, SOURCE.width, SOURCE.height, true)
                    .unwrap();
                draw_frame(encoder, source, &native_pipeline, native_frame.bindings());
                scaler.render(
                    encoder,
                    output,
                    (0, 0, SCALED.width, SCALED.height),
                    format == PixelFormat::Indexed,
                );
            });
            for ((x, y), rgb) in [(5, 7), (7, 9), (9, 8)].into_iter().zip(expected) {
                let actual = scaled[y * SCALED.width as usize + x];
                assert!(
                    actual[..3].iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 2)
                        && actual[3] == 255,
                    "{format:?}, {target:?} at ({x},{y}): expected {rgb:?}, got {actual:?}"
                );
            }
        }
    }
}
