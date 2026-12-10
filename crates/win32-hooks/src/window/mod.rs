//! Win32 windowing subsystem: host window mode management, owned presentation overlay,
//! logical<->physical coordinate mapping, and Win32 API / WndProc / WH_GETMESSAGE hooks.
#![deny(unsafe_code)]
#![allow(non_snake_case)]

mod dialog_template;
mod hook_logic;
#[allow(unsafe_code)]
pub mod hooks;
pub mod host;
pub mod input;
#[allow(unsafe_code)]
pub(crate) mod movie;
pub mod overlay;
pub mod session;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::OnceLock;

use windows::Win32::Foundation::HWND;

pub use crate::win32::geometry::{client_rect, is_window};
use crate::win32::hwnd::{kill_timer, post_message_w, set_timer};
use crate::win32::{current_thread_id, AtomicHwnd};
pub use host::{HostWindow, PresentationMode};
pub use overlay::OverlayWindow;
pub use session::{
    acquire_window, ensure_borderless_fullscreen, has_host_window, is_fullscreen_active,
    notify_logical_mode, on_display_mode_changed, on_restore_display_mode, release_window,
    toggle_fullscreen,
};

/// Callbacks supplied by the display owner (e.g. DirectDraw) so `win32-hooks` has no
/// reverse dependency on the presentation layer.
pub trait HostCallbacks: Send + Sync + 'static {
    fn flush_pending_present(&self, from_timer: bool);
    fn on_host_window_changed(&self);
    fn toggle_fullscreen_hotkey(&self);
    fn is_fullscreen_active(&self) -> bool;
}

static HOST_CALLBACKS: OnceLock<&'static dyn HostCallbacks> = OnceLock::new();

pub fn set_host_callbacks(callbacks: &'static dyn HostCallbacks) {
    let _ = HOST_CALLBACKS.set(callbacks);
}

pub(crate) fn host_callbacks() -> Option<&'static dyn HostCallbacks> {
    HOST_CALLBACKS.get().copied()
}

pub(crate) const WM_APP_FLUSH: u32 = 0x8000 + 0x4321;
pub(crate) const WM_APP_LOGICAL_SIZE: u32 = 0x8000 + 0x4322;
pub(crate) const WM_APP_LOGICAL_DISPLAYCHANGE: u32 = 0x8000 + 0x4323;
pub(crate) const FLUSH_TIMER_ID: usize = 0x434E_4344;

static NEXT_BIND_ID: AtomicUsize = AtomicUsize::new(1);
static ACTIVE_BIND_ID: AtomicUsize = AtomicUsize::new(0);
static BOUND_HWND: AtomicHwnd = AtomicHwnd::new();
static PRESENT_HWND: AtomicHwnd = AtomicHwnd::new();
static BOUND_THREAD: AtomicU32 = AtomicU32::new(0);
static LOGICAL_WIDTH: AtomicU32 = AtomicU32::new(0);
static LOGICAL_HEIGHT: AtomicU32 = AtomicU32::new(0);
static LOGICAL_BPP: AtomicU32 = AtomicU32::new(0);
static MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOGICAL_SCALING_ACTIVE: AtomicBool = AtomicBool::new(false);
static IN_SIZE_MOVE: AtomicBool = AtomicBool::new(false);

pub fn enable_dpi_awareness() {
    crate::win32::enable_dpi_awareness();
}

/// Computes the presentation viewport inside a `target_w x target_h` client area.
/// Shared by both `wgpu` rendering and mouse input mapping so clicks always align pixel-for-pixel.
pub fn compute_viewport(
    width: u32,
    height: u32,
    target_w: u32,
    target_h: u32,
    maintas: bool,
) -> (u32, u32, u32, u32) {
    if !maintas || width == 0 || height == 0 || target_w == 0 || target_h == 0 {
        return (0, 0, target_w.max(1), target_h.max(1));
    }
    let w = (target_h as u64 * width as u64 / height as u64).clamp(1, target_w as u64) as u32;
    let h = (target_w as u64 * height as u64 / width as u64).clamp(1, target_h as u64) as u32;
    ((target_w - w) / 2, (target_h - h) / 2, w, h)
}

pub(crate) fn logical_mode() -> Option<(HWND, u32, u32, u32)> {
    if !LOGICAL_SCALING_ACTIVE.load(Ordering::Relaxed) || !MODE_ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let hwnd = BOUND_HWND.load()?;
    let w = LOGICAL_WIDTH.load(Ordering::Relaxed);
    let h = LOGICAL_HEIGHT.load(Ordering::Relaxed);
    let bpp = LOGICAL_BPP.load(Ordering::Relaxed);
    if w == 0 || h == 0 {
        return None;
    }
    Some((hwnd, w, h, bpp))
}

pub(crate) fn bound_hwnd() -> Option<HWND> {
    BOUND_HWND.load()
}

pub(crate) fn bound_thread_id() -> u32 {
    BOUND_THREAD.load(Ordering::Relaxed)
}

/// Returns true when the caller is on the bound UI thread (or no window is bound yet).
pub fn is_ui_thread_or_unbound() -> bool {
    let bound = BOUND_THREAD.load(Ordering::Relaxed);
    bound == 0 || bound == current_thread_id()
}

pub(crate) fn present_hwnd() -> Option<HWND> {
    PRESENT_HWND.load()
}

pub(crate) fn is_scaling_active() -> bool {
    LOGICAL_SCALING_ACTIVE.load(Ordering::Relaxed)
}

pub(crate) fn is_in_size_move() -> bool {
    IN_SIZE_MOVE.load(Ordering::Relaxed)
}

pub(crate) fn set_in_size_move(active: bool) {
    IN_SIZE_MOVE.store(active, Ordering::Relaxed);
}

pub fn set_present_hwnd(hwnd: HWND) {
    PRESENT_HWND.store(Some(hwnd));
}

pub fn clear_present_hwnd(hwnd: HWND) {
    PRESENT_HWND.clear_if(hwnd);
}

pub(crate) fn is_present_hwnd(hwnd: HWND) -> bool {
    PRESENT_HWND.matches(hwnd)
}

pub(crate) fn next_bind_id() -> usize {
    NEXT_BIND_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn bind_window_with_id(id: usize, hwnd: HWND, scaling_active: bool) {
    if hwnd.is_invalid() {
        return;
    }
    let tid = current_thread_id();
    ACTIVE_BIND_ID.store(id, Ordering::Relaxed);
    BOUND_HWND.store(Some(hwnd));
    BOUND_THREAD.store(tid, Ordering::Relaxed);
    LOGICAL_SCALING_ACTIVE.store(scaling_active, Ordering::Relaxed);
    MODE_ACTIVE.store(false, Ordering::Relaxed);
    IN_SIZE_MOVE.store(false, Ordering::Relaxed);
    hooks::install_subclass(hwnd);
    hooks::install_getmsg_hook(tid);
}

pub(crate) fn set_active_binding_state(id: usize, scaling_active: bool, mode_active: bool) {
    ACTIVE_BIND_ID.store(id, Ordering::Relaxed);
    LOGICAL_SCALING_ACTIVE.store(scaling_active, Ordering::Relaxed);
    MODE_ACTIVE.store(mode_active, Ordering::Relaxed);
}

pub(crate) fn set_logical_dimensions(width: u32, height: u32, bpp: u32) {
    LOGICAL_WIDTH.store(width, Ordering::Relaxed);
    LOGICAL_HEIGHT.store(height, Ordering::Relaxed);
    LOGICAL_BPP.store(bpp, Ordering::Relaxed);
}

pub(crate) fn set_mode_active(active: bool) {
    if BOUND_HWND.load().is_some() {
        MODE_ACTIVE.store(active, Ordering::Relaxed);
    }
}

pub fn set_mode(width: u32, height: u32, bpp: u32, active: bool) {
    set_logical_dimensions(width, height, bpp);
    set_mode_active(active);
}

/// Keeps logical dimensions aligned with the exact primary surface dimensions presented by wgpu.
pub fn sync_presented_size(width: u32, height: u32) {
    if width > 0 && height > 0 && BOUND_HWND.load().is_some() {
        LOGICAL_WIDTH.store(width, Ordering::Relaxed);
        LOGICAL_HEIGHT.store(height, Ordering::Relaxed);
        if LOGICAL_SCALING_ACTIVE.load(Ordering::Relaxed) {
            MODE_ACTIVE.store(true, Ordering::Relaxed);
        }
    }
}

pub fn is_active_owner(bind_id: usize) -> bool {
    bind_id != 0 && ACTIVE_BIND_ID.load(Ordering::Relaxed) == bind_id
}

pub(crate) fn unbind_window(bind_id: usize) {
    if bind_id == 0
        || ACTIVE_BIND_ID
            .compare_exchange(bind_id, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    MODE_ACTIVE.store(false, Ordering::Relaxed);
    LOGICAL_SCALING_ACTIVE.store(false, Ordering::Relaxed);
    IN_SIZE_MOVE.store(false, Ordering::Relaxed);
    BOUND_HWND.store(None);
    BOUND_THREAD.store(0, Ordering::Relaxed);
    movie::clear();
    hooks::uninstall_getmsg_hook();
    hooks::uninstall_subclass();
}

fn flush_window() -> Option<HWND> {
    hooks::subclassed_hwnd().filter(|&hwnd| is_window(hwnd))
}

pub fn can_schedule_flush() -> bool {
    flush_window().is_some()
}

pub fn schedule_flush() -> bool {
    let Some(hwnd) = flush_window() else {
        return false;
    };
    post_message_w(hwnd, WM_APP_FLUSH, Default::default(), Default::default())
}

pub fn arm_flush_timer(ms: u32) {
    if let Some(hwnd) = flush_window() {
        set_timer(hwnd, FLUSH_TIMER_ID, ms.max(1));
    }
}

pub fn disarm_flush_timer() {
    if let Some(hwnd) = flush_window() {
        kill_timer(hwnd, FLUSH_TIMER_ID);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use super::*;

    #[test]
    fn viewport_aspect_ratio_and_stretch() {
        assert_eq!(
            compute_viewport(640, 480, 1920, 1080, true),
            (240, 0, 1440, 1080)
        );
        assert_eq!(
            compute_viewport(640, 480, 1920, 1080, false),
            (0, 0, 1920, 1080)
        );
        assert_eq!(compute_viewport(640, 480, 640, 480, true), (0, 0, 640, 480));
        assert_eq!(compute_viewport(640, 480, 1, 99, true), (0, 49, 1, 1));
    }

    #[test]
    fn stale_unbind_and_present_clear_do_not_clobber_newer_binding() {
        let old_present = HWND(0x1001 as *mut c_void);
        let new_present = HWND(0x2002 as *mut c_void);
        set_present_hwnd(old_present);
        set_present_hwnd(new_present);
        clear_present_hwnd(old_present);
        assert_eq!(present_hwnd(), Some(new_present));
        clear_present_hwnd(new_present);
        assert_eq!(present_hwnd(), None);

        let old_id = NEXT_BIND_ID.fetch_add(1, Ordering::Relaxed);
        let new_id = NEXT_BIND_ID.fetch_add(1, Ordering::Relaxed);
        ACTIVE_BIND_ID.store(new_id, Ordering::Relaxed);
        assert!(!is_active_owner(old_id));
        assert!(is_active_owner(new_id));
        unbind_window(old_id);
        assert!(is_active_owner(new_id));
        ACTIVE_BIND_ID.store(0, Ordering::Relaxed);
    }
}
