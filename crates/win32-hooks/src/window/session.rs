//! Process-level window session controller that decouples `HostWindow`, WndProc subclassing,
//! and runtime presentation preferences from individual `IDirectDraw` COM object lifetimes.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use windows::core::Result;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};

use crate::compat;
use crate::config::Config;
use crate::win32::hwnd::{post_message_w, send_message_w};

use super::host::{HostWindow, PresentationMode};
use super::{
    bind_window_with_id, bound_hwnd, is_active_owner, is_ui_thread_or_unbound, next_bind_id,
    set_active_binding_state, set_logical_dimensions, set_mode_active, unbind_window,
    WM_APP_LOGICAL_DISPLAYCHANGE, WM_APP_LOGICAL_SIZE,
};

#[derive(Default)]
struct SessionState {
    host: Option<HostWindow>,
    preferred_mode: Option<PresentationMode>,
    saved_windowed_rect: Option<RECT>,
}

impl SessionState {
    fn preferred(&self, cfg: &Config) -> (PresentationMode, Option<RECT>) {
        let mode = self.preferred_mode.unwrap_or(if cfg.windowed {
            PresentationMode::Windowed
        } else {
            PresentationMode::BorderlessFullscreen
        });
        (mode, self.saved_windowed_rect)
    }
}

static SESSION: Mutex<SessionState> = Mutex::new(SessionState {
    host: None,
    preferred_mode: None,
    saved_windowed_rect: None,
});
static FULLSCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn is_fullscreen_active() -> bool {
    FULLSCREEN_ACTIVE.load(Ordering::Relaxed)
}

pub fn has_host_window() -> bool {
    SESSION.lock().host.is_some()
}

/// Binds or updates the active game window for a DirectDraw object.
///
/// Installs WndProc subclassing and `WH_GETMESSAGE` *before* mutating host window styles or
/// bounds so physical resize notifications (`WM_SIZE`, `WM_MOVE`, `WM_WINDOWPOSCHANGED`) never
/// leak into the game's original window procedure.
pub fn acquire_window(
    prev_id: usize,
    hwnd: HWND,
    exclusive: bool,
    manage_window: bool,
    logical_w: u32,
    logical_h: u32,
    cfg: &Config,
) -> Result<usize> {
    let mut session = SESSION.lock();
    if hwnd.is_invalid() {
        if prev_id != 0 && is_active_owner(prev_id) {
            if let Some(saved) = session.host.take() {
                FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
                let _ = saved.restore();
            }
            unbind_window(prev_id);
        }
        return Ok(0);
    }

    let same_hwnd = bound_hwnd() == Some(hwnd);
    let reuse_id = prev_id != 0 && is_active_owner(prev_id) && same_hwnd;
    let id = if reuse_id { prev_id } else { next_bind_id() };

    if !same_hwnd {
        // Restore any previous HWND while its subclass is still installed.
        if let Some(old_host) = session.host.take() {
            FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
            let _ = old_host.restore();
        }
        bind_window_with_id(id, hwnd, exclusive);
    } else if manage_window {
        set_active_binding_state(id, exclusive, false);
    } else {
        // Restore host window while scaling is still active so restore's physical WM_SIZE
        // stays shielded from the game's WndProc, then apply the new non-managed state.
        if let Some(saved) = session.host.take() {
            FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
            saved.restore()?;
        }
        set_active_binding_state(id, exclusive, false);
        return Ok(id);
    }

    if manage_window {
        if let Some(host) = session.host.as_mut().filter(|h| h.hwnd() == hwnd) {
            host.on_logical_mode_changed(logical_w, logical_h, cfg);
            FULLSCREEN_ACTIVE.store(host.is_fullscreen(), Ordering::Relaxed);
        } else {
            if let Some(stale) = session.host.take() {
                FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
                let _ = stale.restore();
            }
            let (mode, saved_rect) = session.preferred(cfg);
            let host = HostWindow::enter_with_saved_rect(
                hwnd, mode, logical_w, logical_h, cfg, saved_rect,
            )?;
            FULLSCREEN_ACTIVE.store(host.is_fullscreen(), Ordering::Relaxed);
            session.host = Some(host);
        }
    } else if let Some(saved) = session.host.take() {
        FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
        saved.restore()?;
    }

    if compat::log_enabled() {
        compat::log_msg(&format!(
            "window session acquired: hwnd={:?} id={} exclusive={} manage={} fullscreen={} logical={}x{}",
            hwnd.0,
            id,
            exclusive,
            manage_window,
            FULLSCREEN_ACTIVE.load(Ordering::Relaxed),
            logical_w,
            logical_h,
        ));
    }
    Ok(id)
}

/// Applies a logical display mode change on the active session.
pub fn on_display_mode_changed(
    owner_id: usize,
    width: u32,
    height: u32,
    bpp: u32,
    exclusive: bool,
    manage_window: bool,
    cfg: &Config,
) -> Result<()> {
    let mut session = SESSION.lock();
    set_logical_dimensions(width, height, bpp);
    if is_active_owner(owner_id) {
        if exclusive {
            set_active_binding_state(owner_id, true, true);
            if manage_window {
                if let Some(hwnd) = bound_hwnd() {
                    if let Some(host) = session.host.as_mut().filter(|h| h.hwnd() == hwnd) {
                        host.on_logical_mode_changed(width, height, cfg);
                        FULLSCREEN_ACTIVE.store(host.is_fullscreen(), Ordering::Relaxed);
                    } else {
                        let (mode, saved_rect) = session.preferred(cfg);
                        let host = HostWindow::enter_with_saved_rect(
                            hwnd, mode, width, height, cfg, saved_rect,
                        )?;
                        FULLSCREEN_ACTIVE.store(host.is_fullscreen(), Ordering::Relaxed);
                        session.host = Some(host);
                    }
                }
            }
        } else if bound_hwnd().is_some() {
            set_mode_active(true);
        }
    } else if bound_hwnd().is_some() {
        set_mode_active(true);
    }
    Ok(())
}

/// Delivers synthetic logical `WM_SIZE` and `WM_DISPLAYCHANGE` notifications to the game's
/// original window procedure after all DirectDraw locks have been released.
pub fn notify_logical_mode(owner_id: usize, width: u32, height: u32, bpp: u32) {
    if !is_active_owner(owner_id) {
        return;
    }
    let Some(hwnd) = bound_hwnd() else {
        return;
    };
    let size_lparam = LPARAM((((height as u16) as u32) << 16 | (width as u16) as u32) as isize);
    if is_ui_thread_or_unbound() {
        let _ = send_message_w(hwnd, WM_APP_LOGICAL_SIZE, WPARAM(0), size_lparam);
        let _ = send_message_w(
            hwnd,
            WM_APP_LOGICAL_DISPLAYCHANGE,
            WPARAM(bpp as usize),
            size_lparam,
        );
    } else {
        let _ = post_message_w(hwnd, WM_APP_LOGICAL_SIZE, WPARAM(0), size_lparam);
        let _ = post_message_w(
            hwnd,
            WM_APP_LOGICAL_DISPLAYCHANGE,
            WPARAM(bpp as usize),
            size_lparam,
        );
    }
}

/// Restores host window geometry on `IDirectDraw::RestoreDisplayMode` while keeping runtime
/// fullscreen/windowed preferences intact and keeping WndProc subclassing active across restore.
pub fn on_restore_display_mode(owner_id: usize) {
    let mut session = SESSION.lock();
    if !is_active_owner(owner_id) {
        return;
    }
    if let Some(saved) = session.host.take() {
        FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
        let _ = saved.restore();
    }
    set_active_binding_state(owner_id, false, false);
}

/// Releases a DirectDraw object's ownership of the window session, restoring the host window
/// before removing WndProc subclassing so restore notifications never leak to the game.
pub fn release_window(owner_id: usize) {
    let mut session = SESSION.lock();
    if owner_id == 0 || !is_active_owner(owner_id) {
        return;
    }
    if let Some(saved) = session.host.take() {
        FULLSCREEN_ACTIVE.store(false, Ordering::Relaxed);
        let _ = saved.restore();
    }
    unbind_window(owner_id);
}

/// Toggles between borderless fullscreen and windowed mode and persists the user's choice across
/// subsequent `RestoreDisplayMode` and `DirectDraw` recreations.
pub fn toggle_fullscreen(logical_w: u32, logical_h: u32, cfg: &Config) -> bool {
    let Some(mut session) = SESSION.try_lock() else {
        return false;
    };
    let Some(host) = session.host.as_mut() else {
        return false;
    };
    let Ok(new_mode) = host.toggle_mode(logical_w, logical_h, cfg) else {
        return false;
    };
    let saved_rect = host.saved_windowed_rect();
    session.preferred_mode = Some(new_mode);
    if let Some(rc) = saved_rect {
        session.saved_windowed_rect = Some(rc);
    }
    let now_fs = new_mode == PresentationMode::BorderlessFullscreen;
    FULLSCREEN_ACTIVE.store(now_fs, Ordering::Relaxed);
    if compat::log_enabled() {
        compat::log_msg(&format!(
            "toggled presentation mode: mode={:?} logical={}x{}",
            new_mode, logical_w, logical_h
        ));
    }
    true
}

/// Re-applies borderless fullscreen if the active host window drifted in size or style.
pub fn ensure_borderless_fullscreen() {
    let Some(session) = SESSION.try_lock() else {
        return;
    };
    if let Some(host) = session.host.as_ref() {
        let _ = host.ensure_borderless_fullscreen();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_preference_overrides_ini_default_and_preserves_windowed_rect() {
        let mut state = SessionState::default();
        let windowed_cfg = Config {
            windowed: true,
            ..Config::default()
        };
        let fullscreen_cfg = Config {
            windowed: false,
            ..Config::default()
        };

        assert_eq!(
            state.preferred(&windowed_cfg),
            (PresentationMode::Windowed, None)
        );
        assert_eq!(
            state.preferred(&fullscreen_cfg),
            (PresentationMode::BorderlessFullscreen, None)
        );

        let rect = RECT {
            left: 120,
            top: 80,
            right: 920,
            bottom: 680,
        };
        state.preferred_mode = Some(PresentationMode::BorderlessFullscreen);
        state.saved_windowed_rect = Some(rect);
        assert_eq!(
            state.preferred(&windowed_cfg),
            (PresentationMode::BorderlessFullscreen, Some(rect))
        );

        state.preferred_mode = Some(PresentationMode::Windowed);
        assert_eq!(
            state.preferred(&fullscreen_cfg),
            (PresentationMode::Windowed, Some(rect))
        );
    }
}
