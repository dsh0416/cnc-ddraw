//! Pure wgpu presentation backend with GPU-side pixel unpacking (Indexed / RGB555 / RGB565 / XRGB)
//! and palette/gamma LUT evaluation. All Win32 overlay management lives in `crate::window::OverlayWindow`.
use std::num::NonZeroIsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use raw_window_handle::{Win32WindowHandle, WindowsDisplayHandle};
use windows::Win32::Foundation::HWND;

use crate::compat;
use crate::config::{self, RendererBackend};
use crate::surface::{PixelFormat, SurfaceSlot};
use crate::window::{self, compute_viewport, OverlayWindow};
use shader_glslp::FilterChain;

mod scaling;
#[cfg(test)]
mod scaling_tests;
mod upload;
use scaling::DefaultScaler;
use upload::FrameTextures;

const SLOW_FRAME_THRESHOLD: Duration = Duration::from_millis(30);
const SLOW_FRAME_LOG_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented,
    Hidden,
    Timeout,
    Busy,
}

#[derive(Debug)]
pub enum PresentError {
    Recoverable(String),
    DeviceLost(String),
    Fatal(String),
}

impl std::fmt::Display for PresentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recoverable(m) | Self::DeviceLost(m) | Self::Fatal(m) => f.write_str(m),
        }
    }
}

fn instance_descriptor() -> wgpu::InstanceDescriptor {
    let backends = match config::get().renderer {
        RendererBackend::Dx12 => wgpu::Backends::DX12,
        RendererBackend::Vulkan => wgpu::Backends::VULKAN,
        RendererBackend::Auto => wgpu::Backends::PRIMARY,
    };
    // Always apply WGPU_* env overrides (WGPU_BACKEND, WGPU_DX12_*, WGPU_VALIDATION, etc.)
    // so diagnostic flags work even when `renderer=dx12` is set via `ddraw.ini`.
    wgpu::InstanceDescriptor {
        backends,
        ..Default::default()
    }
    .with_env()
}

fn pick_present_mode(caps: &wgpu::SurfaceCapabilities, vsync: bool) -> wgpu::PresentMode {
    if vsync {
        return wgpu::PresentMode::Fifo;
    }
    if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
        wgpu::PresentMode::Immediate
    } else if caps.present_modes.contains(&wgpu::PresentMode::FifoRelaxed) {
        wgpu::PresentMode::FifoRelaxed
    } else {
        wgpu::PresentMode::Fifo
    }
}

fn create_present_pipeline(
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("DirectDraw GPU unpack and blit"),
        source: wgpu::ShaderSource::Wgsl(include_str!("present.wgsl").into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("DirectDraw presentation"),
        layout: None,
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
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(target_format.into())],
        }),
        multiview: None,
        cache: None,
    })
}

enum Scaler {
    Builtin(DefaultScaler),
    Custom(Box<FilterChain>),
}

pub struct Renderer {
    // Keep wgpu surface/device ahead of `overlay` so the swapchain drops before DestroyWindow.
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    device_lost: Arc<AtomicBool>,
    config: wgpu::SurfaceConfiguration,
    configured: bool,
    pipeline: wgpu::RenderPipeline,
    scaler: Scaler,
    frame: FrameTextures,
    // Upload can precede a timed-out acquire or a 1:1 frame that bypasses the scaler.
    original_dirty: bool,
    last_slow_log: Option<Instant>,
    slow_frames_since_log: u32,
    overlay: OverlayWindow,
}

impl Renderer {
    /// The DirectDraw client owns `window` and must release the display before destroying it.
    pub fn new(window: isize) -> Result<Self, String> {
        let _ = NonZeroIsize::new(window).ok_or("a game window is required")?;
        let game_hwnd = HWND(window as *mut _);
        let overlay = OverlayWindow::new(game_hwnd)?;
        let mut raw = Win32WindowHandle::new(overlay.raw_handle()?);
        raw.hinstance = Some(overlay.hinstance());

        let instance = wgpu::Instance::new(&instance_descriptor());
        // SAFETY: `overlay` owns the Win32 presentation HWND and is declared after `surface`
        // in `Renderer`, so `surface` is always dropped before `overlay` destroys the window.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_window_handle: raw.into(),
                raw_display_handle: WindowsDisplayHandle::new().into(),
            })
        }
        .map_err(|err| format!("creating window surface: {err}"))?;

        let power_preference =
            wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::HighPerformance);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .map_err(|err| format!("selecting adapter: {err}"))?;
        let mut required_features = wgpu::Features::empty();
        if adapter
            .features()
            .contains(wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER)
        {
            required_features |= wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER;
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("DirectDraw device"),
            required_features,
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|err| format!("creating GPU device: {err}"))?;

        // wgpu's default error handler panics. Log non-fatal errors and only mark device_lost
        // when the GPU device is actually lost so transient glitches never permanently freeze.
        let device_lost = Arc::new(AtomicBool::new(false));
        let lost_flag = Arc::clone(&device_lost);
        device.on_uncaptured_error(Arc::new(move |err: wgpu::Error| {
            compat::log_msg(&format!("wgpu uncaptured error: {err}"));
            if matches!(err, wgpu::Error::OutOfMemory { .. }) {
                lost_flag.store(true, Ordering::Relaxed);
            }
        }));
        let lost_flag = Arc::clone(&device_lost);
        device.set_device_lost_callback(move |reason, message| {
            compat::log_msg(&format!("wgpu device lost ({reason:?}): {message}"));
            lost_flag.store(true, Ordering::Relaxed);
        });

        // Delay the first configure until the HWND has a drawable client area.
        let mut surface_cfg = surface
            .get_default_config(&adapter, 1, 1)
            .ok_or("no presentation format for the game window")?;
        let caps = surface.get_capabilities(&adapter);
        surface_cfg.present_mode = pick_present_mode(&caps, config::get().vsync);

        let shader_path = config::get().resolved_shader_path();
        // Both scalers interpolate game color values. A non-sRGB target can take
        // their output directly without an extra transfer function in the shader.
        if let Some(&non_srgb) = caps.formats.iter().find(|f| !f.is_srgb()) {
            surface_cfg.format = non_srgb;
        }

        let filter_chain = match shader_path {
            Some(path) => match FilterChain::load(&device, &queue, &path, surface_cfg.format) {
                Ok(chain) => {
                    compat::log_msg(&format!("loaded RetroArch shader: {}", path.display()));
                    Some(chain)
                }
                Err(err) => {
                    compat::log_msg(&format!(
                        "failed to load shader {} (falling back to default present): {err}",
                        path.display()
                    ));
                    None
                }
            },
            None => None,
        };

        let unpack_target_format = if filter_chain.is_some() {
            wgpu::TextureFormat::Rgba8Unorm
        } else {
            surface_cfg.format
        };

        let pipeline = create_present_pipeline(&device, unpack_target_format);
        let scaler = match filter_chain {
            Some(chain) => Scaler::Custom(Box::new(chain)),
            None => Scaler::Builtin(DefaultScaler::new(&device, surface_cfg.format)),
        };
        if device_lost.load(Ordering::Relaxed) {
            return Err("GPU device lost during initialization".into());
        }
        if compat::log_enabled() {
            let info = adapter.get_info();
            compat::log_msg(&format!(
                "wgpu initialized: backend={:?} adapter={:?} type={:?} pci={:04x}:{:04x} driver={:?} ({:?}) present_mode={:?} format={:?} latency={} available_modes={:?}",
                info.backend,
                info.name,
                info.device_type,
                info.vendor,
                info.device,
                info.driver,
                info.driver_info,
                surface_cfg.present_mode,
                surface_cfg.format,
                surface_cfg.desired_maximum_frame_latency,
                caps.present_modes,
            ));
            if info.device_type == wgpu::DeviceType::Cpu {
                compat::log_msg(
                    "WARNING: wgpu selected a CPU software adapter (WARP); hardware GPU may have failed initialization",
                );
            }
        }
        let frame = FrameTextures::new(&device, &pipeline, unpack_target_format);
        Ok(Self {
            surface,
            device,
            queue,
            device_lost,
            config: surface_cfg,
            configured: false,
            pipeline,
            scaler,
            frame,
            original_dirty: true,
            last_slow_log: None,
            slow_frames_since_log: 0,
            overlay,
        })
    }

    pub fn sync_overlay(&mut self) {
        let _ = self.overlay.sync_to_owner();
    }

    /// Presents the primary surface while holding its mutex ONLY for the brief GPU texture
    /// upload (`queue.write_texture`), never across swapchain acquire or `output.present()`.
    /// `on_uploaded` is invoked before dropping the surface lock so callers can clear their
    /// dirty bit without racing subsequent worker-thread writes.
    pub fn present_surface(
        &mut self,
        primary: &SurfaceSlot,
        allow_current_thread_lock: bool,
        on_uploaded: impl FnOnce(),
    ) -> Result<PresentOutcome, PresentError> {
        if self.device_lost.load(Ordering::Relaxed) {
            return Err(PresentError::DeviceLost("GPU device lost".into()));
        }
        let trace = compat::log_enabled();
        let t_start = trace.then(Instant::now);
        let limit = self.device.limits().max_texture_dimension_2d;
        let Some((target_w, target_h)) = self
            .overlay
            .sync_to_owner()
            .map_err(PresentError::Recoverable)?
        else {
            return Ok(PresentOutcome::Hidden);
        };
        let t_after_overlay = trace.then(Instant::now);
        if target_w > limit || target_h > limit {
            return Err(PresentError::Fatal(format!(
                "window exceeds the adapter's texture limit of {limit}"
            )));
        }

        // Hold the primary surface mutex ONLY while validating, building the 1 KB LUT, and
        // staging pixels into wgpu's upload buffer (~20-30 us) so concurrent worker threads
        // calling Primary->Lock() are never stalled across swapchain acquire/present.
        let (width, height, format) = {
            let mut guard = primary.lock();
            let busy = if allow_current_thread_lock {
                guard.locked_by_other_thread()
            } else {
                guard.locked()
            };
            if busy {
                return Ok(PresentOutcome::Busy);
            }
            let (width, height) = (guard.width, guard.height);
            if width == 0 || height == 0 || width > limit || height > limit {
                return Err(PresentError::Fatal(format!(
                    "unsupported frame dimensions {width}x{height}"
                )));
            }
            let format = guard.pixel_format();
            let pitch = guard.pitch();
            let min_row = width
                .checked_mul(format.bytes() as u32)
                .ok_or_else(|| PresentError::Fatal("frame row size overflow".into()))?;
            if pitch < min_row
                || (pitch as usize).checked_mul(height as usize) != Some(guard.byte_len())
            {
                return Err(PresentError::Fatal(
                    "incorrect raw frame buffer length".into(),
                ));
            }
            let lut = guard
                .build_lut()
                .map_err(|err| PresentError::Fatal(format!("building frame LUT: {err}")))?;
            window::sync_presented_size(width, height);
            self.original_dirty |= self
                .frame
                .upload(&self.device, &self.queue, &mut guard, &lut);
            on_uploaded();
            (width, height, format)
        };
        let t_after_upload = trace.then(Instant::now);

        if !self.configured || (target_w, target_h) != (self.config.width, self.config.height) {
            self.config.width = target_w;
            self.config.height = target_h;
            self.surface.configure(&self.device, &self.config);
            if self.device_lost.load(Ordering::Relaxed) {
                return Err(PresentError::DeviceLost(
                    "GPU device lost on configure".into(),
                ));
            }
            self.configured = true;
        }
        let t_after_cfg = trace.then(Instant::now);

        let mut acquired = self.surface.get_current_texture();
        if matches!(
            acquired,
            Err(wgpu::SurfaceError::Lost
                | wgpu::SurfaceError::Outdated
                | wgpu::SurfaceError::Other)
        ) {
            self.configured = false;
            self.surface.configure(&self.device, &self.config);
            if self.device_lost.load(Ordering::Relaxed) {
                return Err(PresentError::DeviceLost(
                    "GPU device lost during reconfigure".into(),
                ));
            }
            self.configured = true;
            acquired = self.surface.get_current_texture();
        }
        let t_after_acquire = trace.then(Instant::now);
        let output = match acquired {
            Ok(output) => output,
            Err(wgpu::SurfaceError::Timeout) => {
                compat::log_msg("wgpu get_current_texture timeout");
                return Ok(PresentOutcome::Timeout);
            }
            Err(wgpu::SurfaceError::OutOfMemory) => {
                self.configured = false;
                return Err(PresentError::DeviceLost("surface out of memory".into()));
            }
            Err(err) => {
                self.configured = false;
                compat::log_msg(&format!(
                    "wgpu get_current_texture recoverable error: {err}"
                ));
                return Err(PresentError::Recoverable(format!(
                    "acquiring presentation texture: {err}"
                )));
            }
        };
        self.configured = !output.suboptimal;
        let bindings = self.frame.bindings();
        let view = output.texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let viewport = compute_viewport(width, height, target_w, target_h, config::get().maintas);
        let (vx, vy, vw, vh) = viewport;
        let direct = matches!(self.scaler, Scaler::Builtin(_)) && (vw, vh) == (width, height);
        let unpack_target = match &mut self.scaler {
            Scaler::Builtin(_) if direct => Some(&view),
            Scaler::Builtin(scaler) => {
                scaler.prepare_source(&self.device, width, height, self.original_dirty)
            }
            Scaler::Custom(chain) => {
                chain.prepare_original_if_changed(&self.device, width, height, self.original_dirty)
            }
        };
        if let Some(target) = unpack_target {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("DirectDraw unpack"),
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
            if direct {
                pass.set_viewport(vx as f32, vy as f32, vw as f32, vh as f32, 0.0, 1.0);
            }
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bindings, &[]);
            pass.draw(0..3, 0..1);
        }
        if !direct {
            match &mut self.scaler {
                Scaler::Builtin(scaler) => scaler.render(
                    &mut encoder,
                    &view,
                    viewport,
                    format == PixelFormat::Indexed,
                ),
                Scaler::Custom(chain) => {
                    chain.render(&self.device, &self.queue, &mut encoder, &view, viewport)
                }
            }
            self.original_dirty = false;
        }
        self.queue.submit([encoder.finish()]);
        let t_after_submit = trace.then(Instant::now);
        output.present();
        if let (Some(t0), Some(t1), Some(t2), Some(t3), Some(t4), Some(t5)) = (
            t_start,
            t_after_overlay,
            t_after_upload,
            t_after_cfg,
            t_after_acquire,
            t_after_submit,
        ) {
            let t6 = Instant::now();
            let total = t6.saturating_duration_since(t0);
            if total >= SLOW_FRAME_THRESHOLD {
                self.slow_frames_since_log = self.slow_frames_since_log.saturating_add(1);
                if self.last_slow_log.is_none_or(|last| {
                    t6.saturating_duration_since(last) >= SLOW_FRAME_LOG_INTERVAL
                }) {
                    let ms = |a: Instant, b: Instant| {
                        b.saturating_duration_since(a).as_secs_f64() * 1000.0
                    };
                    compat::log_msg(&format!(
                        "slow present ({:.2}ms, slow_frames={}, {}x{}->{}x{}): overlay={:.2}ms upload={:.2}ms cfg={:.2}ms acquire={:.2}ms submit={:.2}ms present={:.2}ms",
                        total.as_secs_f64() * 1000.0,
                        self.slow_frames_since_log,
                        width,
                        height,
                        target_w,
                        target_h,
                        ms(t0, t1),
                        ms(t1, t2),
                        ms(t2, t3),
                        ms(t3, t4),
                        ms(t4, t5),
                        ms(t5, t6),
                    ));
                    self.slow_frames_since_log = 0;
                    self.last_slow_log = Some(t6);
                }
            }
        }
        if self.device_lost.load(Ordering::Relaxed) {
            return Err(PresentError::DeviceLost(
                "GPU device lost after present".into(),
            ));
        }
        Ok(PresentOutcome::Presented)
    }
}

#[cfg(test)]
mod tests {
    use super::upload::UploadedPixels;
    use crate::surface::PixelChanges;
    use crate::{draw::DisplayShared, palette, surface};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::{DirectDraw::*, Gdi::PALETTEENTRY};

    #[test]
    fn palette_animation_reuses_indices_until_pixels_change() {
        let display = DisplayShared::new(4, 2, 8);
        let primary_desc = DDSURFACEDESC {
            dwSize: size_of::<DDSURFACEDESC>() as u32,
            dwFlags: DDSD_CAPS as u32,
            ddsCaps: DDSCAPS {
                dwCaps: DDSCAPS_PRIMARYSURFACE as u32,
            },
            ..Default::default()
        };
        let mut colors = [PALETTEENTRY::default(); 256];
        let mut pixels = UploadedPixels::default();
        // SAFETY: The descriptors and palette entries live through each COM call.
        unsafe {
            let primary = surface::create_surface(display.clone(), &primary_desc).unwrap();
            let slot = display.primary_slot().unwrap();
            let palette = palette::create_palette(
                (DDPCAPS_8BIT | DDPCAPS_ALLOW256) as u32,
                colors.as_ptr(),
                display,
            )
            .unwrap();
            primary.SetPalette(&palette).unwrap();
            assert_ne!(pixels.update(&mut slot.lock()), PixelChanges::Unchanged);
            colors[0].peRed = 255;
            palette.SetEntries(0, 0, 1, colors.as_mut_ptr()).unwrap();
            assert_eq!(slot.lock().build_lut().unwrap()[0], [255, 0, 0, 255]);
            assert_eq!(pixels.update(&mut slot.lock()), PixelChanges::Unchanged);

            let mut desc = DDSURFACEDESC {
                dwSize: primary_desc.dwSize,
                ..Default::default()
            };
            primary
                .Lock(std::ptr::null_mut(), &mut desc, 0, HANDLE::default())
                .unwrap();
            *desc.lpSurface.cast::<u8>() = 1;
            primary.Unlock(desc.lpSurface).unwrap();
            assert_ne!(pixels.update(&mut slot.lock()), PixelChanges::Unchanged);

            primary.GetSurfaceDesc(&mut desc).unwrap();
            pixels.update(&mut slot.lock());
            assert_eq!(pixels.update(&mut slot.lock()), PixelChanges::Unchanged);
            *desc.lpSurface.cast::<u8>() = 2;
            assert_ne!(pixels.update(&mut slot.lock()), PixelChanges::Unchanged);
            assert_eq!(
                UploadedPixels::default().update(&mut slot.lock()),
                PixelChanges::Full
            );
        }
    }
}
