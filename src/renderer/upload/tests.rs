use super::super::create_present_pipeline;
use super::FrameTextures;
use crate::{draw::DisplayShared, surface};
use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::DirectDraw::*;

const SIZE: wgpu::Extent3d = wgpu::Extent3d {
    width: 4,
    height: 3,
    depth_or_array_layers: 1,
};
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn render_pixels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipeline: &wgpu::RenderPipeline,
    bindings: &wgpu::BindGroup,
) -> Vec<[u8; 4]> {
    let output = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("unpacked test frame"),
        size: SIZE,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = output.create_view(&Default::default());
    let row_pitch = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("unpacked pixels"),
        size: u64::from(row_pitch * SIZE.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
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
    encoder.copy_texture_to_buffer(
        output.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(row_pitch),
                ..Default::default()
            },
        },
        SIZE,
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
        pixels.extend_from_slice(row[..SIZE.width as usize * 4].as_chunks::<4>().0);
    }
    pixels
}

#[test]
fn pitched_partial_uploads_and_flip_page_reuse_render_correct_pixels() {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default().with_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
        eprintln!("Skipping texture readback: no GPU adapter");
        return;
    };
    let info = adapter.get_info();
    if info.device_type == wgpu::DeviceType::Cpu
        && info.backend == wgpu::Backend::Dx12
        && std::env::var_os("CI").is_some()
    {
        // The older WARP driver on Windows CI loses its device during texture readback.
        eprintln!("Skipping texture readback on CI WARP adapter");
        return;
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits::downlevel_defaults(),
        ..Default::default()
    }))
    .unwrap();
    let pipeline = create_present_pipeline(&device, FORMAT);
    let mut frames = FrameTextures::new(&device, &pipeline, FORMAT);
    let display = DisplayShared::new(SIZE.width, SIZE.height, 32);
    let desc = DDSURFACEDESC {
        dwSize: size_of::<DDSURFACEDESC>() as u32,
        dwFlags: (DDSD_CAPS | DDSD_BACKBUFFERCOUNT) as u32,
        dwBackBufferCount: 1,
        ddsCaps: DDSCAPS {
            dwCaps: (DDSCAPS_PRIMARYSURFACE | DDSCAPS_COMPLEX | DDSCAPS_FLIP) as u32,
        },
        ..Default::default()
    };
    // SAFETY: Surfaces own their memory. Each locked rectangle contains one writable
    // XRGB pixel, and every COM descriptor and output lives through its call.
    unsafe {
        let front = surface::create_surface(display.clone(), &desc).unwrap();
        let mut back = None;
        front
            .GetAttachedSurface(
                &mut DDSCAPS {
                    dwCaps: DDSCAPS_BACKBUFFER as u32,
                },
                &mut back,
            )
            .unwrap();
        let back = back.unwrap();
        let mut pitched = DDSURFACEDESC {
            dwFlags: DDSD_PITCH as u32,
            dwSize: desc.dwSize,
            ..Default::default()
        };
        pitched.Anonymous1.lPitch = 24; // 16 visible bytes followed by 8 padding bytes.
        for page in [&front, &back] {
            page.cast::<IDirectDrawSurface3>()
                .unwrap()
                .SetSurfaceDesc(&mut pitched, 0)
                .unwrap();
        }
        let slot = display.primary_slot().unwrap();
        let upload = |frames: &mut FrameTextures| {
            let mut data = slot.lock();
            let lut = data.build_lut().unwrap();
            frames.upload(&device, &queue, &mut data, &lut)
        };
        assert!(upload(&mut frames));
        let first_texture = frames.pages.back().unwrap().texture.clone();
        let first_bindings = frames.bindings().clone();

        // A GPU-only green marker makes an accidental full upload observable: the CPU has black here.
        queue.write_texture(
            first_texture.as_image_copy(),
            &[0, 255, 0, 0],
            Default::default(),
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        assert!(!upload(&mut frames));
        let gamma = front.cast::<IDirectDrawGammaControl>().unwrap();
        let mut ramp = DDGAMMARAMP::default();
        gamma.GetGammaRamp(0, &mut ramp).unwrap();
        ramp.red[0] = 0x4040;
        gamma.SetGammaRamp(0, &mut ramp).unwrap();
        assert!(upload(&mut frames)); // Original must be unpacked using the new LUT.

        for (x, y, color) in [(2, 1, 0xff0000u32), (3, 2, 0x0000ff)] {
            let mut rect = RECT {
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
            };
            let mut lock = DDSURFACEDESC {
                dwSize: desc.dwSize,
                ..Default::default()
            };
            front
                .Lock(
                    &mut rect,
                    &mut lock,
                    DDLOCK_WRITEONLY as u32,
                    HANDLE::default(),
                )
                .unwrap();
            assert_eq!(lock.Anonymous1.lPitch, 24);
            lock.lpSurface.cast::<u32>().write_unaligned(color);
            front.Unlock(lock.lpSurface).unwrap();
        }
        assert!(upload(&mut frames));
        front.Flip(None, 0).unwrap();
        assert!(upload(&mut frames));
        assert_ne!(frames.bindings(), &first_bindings);
        let black = [64, 0, 0, 255]; // Gamma-adjusted black.
        assert_eq!(
            render_pixels(&device, &queue, &pipeline, frames.bindings()),
            [black; 12]
        );

        front.Flip(None, 0).unwrap();
        assert!(upload(&mut frames)); // The unpacked Original still shows the other page.
        assert_eq!(frames.pages.back().unwrap().texture, first_texture);
        assert_eq!(frames.bindings(), &first_bindings);
        let mut expected = [black; 12];
        expected[0] = [64, 255, 0, 255];
        expected[6] = [255, 0, 0, 255];
        expected[11] = [64, 0, 255, 255];
        assert_eq!(
            render_pixels(&device, &queue, &pipeline, frames.bindings()),
            expected
        );
    }
}
