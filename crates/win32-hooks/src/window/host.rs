//! Game host HWND lifecycle: borderless fullscreen, windowed mode, live Alt+Enter toggle,
//! and lossless restoration of original window style and placement.
#![forbid(unsafe_code)]

use windows::core::Result;
use windows::Win32::Foundation::{E_INVALIDARG, HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GWL_STYLE, HWND_NOTOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, WINDOWPLACEMENT, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CAPTION, WS_CHILD,
    WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_STATICEDGE, WS_EX_TOPMOST, WS_EX_WINDOWEDGE,
    WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    WS_VISIBLE,
};

use crate::compat;
use crate::config::Config;
use crate::win32::geometry::{adjust_window_rect_ex, is_window, monitor_info, window_rect};
use crate::win32::hwnd::{
    ex_style, is_iconic, set_window_long, set_window_placement, set_window_pos, style,
    window_placement, SendHwnd,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationMode {
    BorderlessFullscreen,
    Windowed,
}

#[derive(Clone, Copy)]
pub struct HostWindow {
    hwnd: SendHwnd,
    placement: WINDOWPLACEMENT,
    orig_style: i32,
    orig_ex_style: i32,
    mode: PresentationMode,
    saved_windowed_rect: Option<RECT>,
    has_custom_window_rect: bool,
}

impl HostWindow {
    pub fn enter(
        hwnd: HWND,
        mode: PresentationMode,
        logical_w: u32,
        logical_h: u32,
        cfg: &Config,
    ) -> Result<Self> {
        Self::enter_with_saved_rect(hwnd, mode, logical_w, logical_h, cfg, None)
    }

    pub fn enter_with_saved_rect(
        hwnd: HWND,
        mode: PresentationMode,
        logical_w: u32,
        logical_h: u32,
        cfg: &Config,
        saved_windowed_rect: Option<RECT>,
    ) -> Result<Self> {
        let orig_style = style(hwnd);
        if orig_style as u32 & WS_CHILD.0 != 0 {
            return Err(E_INVALIDARG.into());
        }
        let placement = window_placement(hwnd)?;
        let saved_windowed_rect =
            saved_windowed_rect.filter(|r| r.right > r.left && r.bottom > r.top);
        let mut host = Self {
            hwnd: SendHwnd(hwnd),
            placement,
            orig_style,
            orig_ex_style: ex_style(hwnd),
            mode,
            saved_windowed_rect,
            has_custom_window_rect: saved_windowed_rect.is_some(),
        };
        let result = match mode {
            PresentationMode::BorderlessFullscreen => host.apply_borderless_fullscreen(),
            PresentationMode::Windowed => host.apply_windowed(logical_w, logical_h, cfg),
        };
        if let Err(err) = result {
            let _ = host.restore();
            return Err(err);
        }
        Ok(host)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd.get()
    }

    pub fn is_fullscreen(&self) -> bool {
        self.mode == PresentationMode::BorderlessFullscreen
    }

    pub fn saved_windowed_rect(&self) -> Option<RECT> {
        self.saved_windowed_rect
    }

    pub fn toggle_mode(
        &mut self,
        logical_w: u32,
        logical_h: u32,
        cfg: &Config,
    ) -> Result<PresentationMode> {
        match self.mode {
            PresentationMode::BorderlessFullscreen => {
                self.apply_windowed(logical_w, logical_h, cfg)?;
                self.mode = PresentationMode::Windowed;
            }
            PresentationMode::Windowed => {
                if let Some(rc) = window_rect(self.hwnd.get())
                    .ok()
                    .filter(|r| r.right > r.left && r.bottom > r.top)
                {
                    self.saved_windowed_rect = Some(rc);
                    self.has_custom_window_rect = true;
                }
                self.apply_borderless_fullscreen()?;
                self.mode = PresentationMode::BorderlessFullscreen;
            }
        }
        Ok(self.mode)
    }

    /// Keeps borderless fullscreen aligned with its monitor on mode switches, or updates
    /// windowed size when the user hasn't configured a fixed size or manually resized/moved.
    pub fn on_logical_mode_changed(&mut self, logical_w: u32, logical_h: u32, cfg: &Config) {
        match self.mode {
            PresentationMode::BorderlessFullscreen => {
                let _ = self.ensure_borderless_fullscreen();
            }
            PresentationMode::Windowed => {
                if !self.has_custom_window_rect && cfg.width == 0 && cfg.height == 0 {
                    let _ = self.apply_windowed(logical_w, logical_h, cfg);
                }
            }
        }
    }

    /// Re-applies borderless fullscreen style and monitor bounds if the host HWND drifted
    /// (e.g. an unhooked resize or style change during a game mode transition).
    pub fn ensure_borderless_fullscreen(&self) -> Result<()> {
        if self.mode != PresentationMode::BorderlessFullscreen {
            return Ok(());
        }
        let hwnd = self.hwnd.get();
        if !is_window(hwnd) || is_iconic(hwnd) {
            return Ok(());
        }
        let info = monitor_info(hwnd)?;
        let stripped_ex = WS_EX_CLIENTEDGE.0
            | WS_EX_WINDOWEDGE.0
            | WS_EX_DLGMODALFRAME.0
            | WS_EX_STATICEDGE.0
            | WS_EX_TOPMOST.0;
        let cur_style = style(hwnd) as u32;
        let cur_ex_style = ex_style(hwnd) as u32;
        let style_ok = cur_style & WS_OVERLAPPEDWINDOW.0 == 0
            && cur_style & WS_POPUP.0 != 0
            && cur_ex_style & stripped_ex == 0;
        let rect_ok = window_rect(hwnd).is_ok_and(|rc| rc == info.rcMonitor);
        if style_ok && rect_ok {
            return Ok(());
        }
        if compat::log_enabled() {
            let cur_rc = window_rect(hwnd).ok();
            compat::log_msg(&format!(
                "borderless fullscreen drifted: hwnd={:?} style={:#x} ex_style={:#x} rect={:?} monitor={:?}; restoring",
                hwnd.0,
                cur_style,
                cur_ex_style,
                cur_rc.map(|r| (r.left, r.top, r.right, r.bottom)),
                (
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right,
                    info.rcMonitor.bottom,
                ),
            ));
        }
        self.apply_borderless_fullscreen()
    }

    fn apply_borderless_fullscreen(&self) -> Result<()> {
        let hwnd = self.hwnd.get();
        let info = monitor_info(hwnd)?;
        let rect = info.rcMonitor;
        let stripped_ex = WS_EX_CLIENTEDGE.0
            | WS_EX_WINDOWEDGE.0
            | WS_EX_DLGMODALFRAME.0
            | WS_EX_STATICEDGE.0
            | WS_EX_TOPMOST.0;
        let visible = (style(hwnd) as u32) & WS_VISIBLE.0;
        let next_style =
            (((self.orig_style as u32 & !WS_OVERLAPPEDWINDOW.0) | WS_POPUP.0) | visible) as i32;
        let next_ex_style = (self.orig_ex_style as u32 & !stripped_ex) as i32;
        set_window_long(hwnd, GWL_STYLE, next_style)?;
        set_window_long(hwnd, GWL_EXSTYLE, next_ex_style)?;
        // Explicitly demote out of the Topmost band (legacy games like RA2 create their
        // main HWND with WS_EX_TOPMOST) so Alt+Tab lets other windows rise cleanly above us.
        let res = set_window_pos(
            hwnd,
            Some(HWND_NOTOPMOST),
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
        if compat::log_enabled() {
            compat::log_msg(&format!(
                "apply_borderless_fullscreen: hwnd={:?} monitor=({},{},{},{}) style={:#x} ex_style={:#x}",
                hwnd.0,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                next_style as u32,
                next_ex_style as u32,
            ));
        }
        res
    }

    fn apply_windowed(&mut self, logical_w: u32, logical_h: u32, cfg: &Config) -> Result<()> {
        let hwnd = self.hwnd.get();
        let info = monitor_info(hwnd)?;
        let work = info.rcWork;
        let mut next_style = (self.orig_style as u32) & !(WS_POPUP.0 | WS_OVERLAPPEDWINDOW.0);
        if cfg.border {
            next_style |= WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0;
            if cfg.resizable {
                next_style |= WS_THICKFRAME.0 | WS_MAXIMIZEBOX.0;
            }
        } else {
            next_style |= WS_POPUP.0;
        }
        let next_ex_style = (self.orig_ex_style as u32) & !WS_EX_TOPMOST.0;
        set_window_long(hwnd, GWL_STYLE, next_style as i32)?;
        set_window_long(hwnd, GWL_EXSTYLE, next_ex_style as i32)?;

        let (x, y, win_w, win_h) = if let Some(rc) = self.saved_windowed_rect {
            (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top)
        } else {
            let client_w = if cfg.width > 0 {
                cfg.width
            } else {
                logical_w.max(320)
            } as i32;
            let client_h = if cfg.height > 0 {
                cfg.height
            } else {
                logical_h.max(200)
            } as i32;
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: client_w,
                bottom: client_h,
            };
            adjust_window_rect_ex(
                &mut rc,
                WINDOW_STYLE(next_style),
                false,
                WINDOW_EX_STYLE(next_ex_style),
            );
            let max_w = (work.right - work.left).max(320);
            let max_h = (work.bottom - work.top).max(200);
            let w = (rc.right - rc.left).min(max_w);
            let h = (rc.bottom - rc.top).min(max_h);
            let x = cfg.pos_x.unwrap_or_else(|| work.left + (max_w - w) / 2);
            let y = cfg.pos_y.unwrap_or_else(|| work.top + (max_h - h) / 2);
            (x, y, w, h)
        };

        let res = set_window_pos(
            hwnd,
            Some(HWND_NOTOPMOST),
            x,
            y,
            win_w,
            win_h,
            SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
        if compat::log_enabled() {
            compat::log_msg(&format!(
                "apply_windowed: hwnd={:?} rect=({},{},{}x{}) logical={}x{} style={:#x}",
                hwnd.0, x, y, win_w, win_h, logical_w, logical_h, next_style,
            ));
        }
        res
    }

    pub fn restore(self) -> Result<()> {
        let hwnd = self.hwnd.get();
        if !is_window(hwnd) {
            return Ok(());
        }
        set_window_long(hwnd, GWL_STYLE, self.orig_style)?;
        set_window_long(hwnd, GWL_EXSTYLE, self.orig_ex_style)?;
        set_window_placement(hwnd, &self.placement)?;
        set_window_pos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::hwnd::{create_window_ex_w, destroy_window};
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE;

    #[test]
    fn host_window_enters_toggles_and_restores_original_style_and_rect() {
        let hwnd = create_window_ex_w(
            WS_EX_TOPMOST,
            w!("STATIC"),
            w!("cnc-ddraw-host-test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            640,
            480,
            None,
            None,
        )
        .unwrap();
        let orig_style = style(hwnd);
        let orig_rect = window_rect(hwnd).unwrap();
        assert!(ex_style(hwnd) as u32 & WS_EX_TOPMOST.0 != 0);

        let cfg = Config {
            width: 800,
            height: 600,
            border: true,
            resizable: true,
            ..Config::default()
        };
        let mut host =
            HostWindow::enter(hwnd, PresentationMode::BorderlessFullscreen, 800, 600, &cfg)
                .unwrap();
        assert!(host.is_fullscreen());
        assert_eq!(ex_style(hwnd) as u32 & WS_EX_TOPMOST.0, 0);

        let next = host.toggle_mode(800, 600, &cfg).unwrap();
        assert_eq!(next, PresentationMode::Windowed);
        assert!(!host.is_fullscreen());
        let win_style = style(hwnd) as u32;
        assert!(win_style & WS_CAPTION.0 != 0);
        assert!(win_style & WS_THICKFRAME.0 != 0);
        assert_eq!(ex_style(hwnd) as u32 & WS_EX_TOPMOST.0, 0);

        let back = host.toggle_mode(800, 600, &cfg).unwrap();
        assert_eq!(back, PresentationMode::BorderlessFullscreen);

        host.restore().unwrap();
        assert_eq!(style(hwnd), orig_style);
        let restored = window_rect(hwnd).unwrap();
        assert_eq!(restored, orig_rect);

        destroy_window(hwnd);
    }

    #[test]
    fn borderless_fullscreen_recovers_on_mode_change_after_external_resize() {
        let hwnd = create_window_ex_w(
            WS_EX_TOPMOST,
            w!("STATIC"),
            w!("cnc-ddraw-host-recover-test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            640,
            480,
            None,
            None,
        )
        .unwrap();
        let cfg = Config::default();
        let mut host = HostWindow::enter(
            hwnd,
            PresentationMode::BorderlessFullscreen,
            1024,
            768,
            &cfg,
        )
        .unwrap();
        let monitor = monitor_info(hwnd).unwrap().rcMonitor;
        assert_eq!(window_rect(hwnd).unwrap(), monitor);

        // Simulate an unhooked resize + style change back to a smaller overlapped window.
        set_window_long(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as i32).unwrap();
        set_window_pos(
            hwnd,
            None,
            120,
            120,
            800,
            600,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .unwrap();
        assert_ne!(window_rect(hwnd).unwrap(), monitor);

        host.on_logical_mode_changed(800, 600, &cfg);
        assert_eq!(window_rect(hwnd).unwrap(), monitor);
        let cur_style = style(hwnd) as u32;
        assert_eq!(cur_style & WS_OVERLAPPEDWINDOW.0, 0);
        assert_ne!(cur_style & WS_POPUP.0, 0);
        assert_ne!(cur_style & WS_VISIBLE.0, 0);

        host.restore().unwrap();
        destroy_window(hwnd);
    }

    #[test]
    fn enter_with_saved_rect_preserves_windowed_bounds_across_recreation() {
        let hwnd = create_window_ex_w(
            Default::default(),
            w!("STATIC"),
            w!("cnc-ddraw-host-saved-rect-test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            640,
            480,
            None,
            None,
        )
        .unwrap();
        let cfg = Config {
            windowed: true,
            width: 800,
            height: 600,
            border: true,
            resizable: true,
            ..Config::default()
        };
        let mut host = HostWindow::enter(hwnd, PresentationMode::Windowed, 800, 600, &cfg).unwrap();
        set_window_pos(
            hwnd,
            None,
            180,
            140,
            720,
            540,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .unwrap();
        let custom_rect = window_rect(hwnd).unwrap();
        assert_eq!(
            host.toggle_mode(800, 600, &cfg).unwrap(),
            PresentationMode::BorderlessFullscreen
        );
        let saved = host.saved_windowed_rect();
        assert_eq!(saved, Some(custom_rect));
        host.restore().unwrap();

        let mut recreated = HostWindow::enter_with_saved_rect(
            hwnd,
            PresentationMode::BorderlessFullscreen,
            800,
            600,
            &cfg,
            saved,
        )
        .unwrap();
        assert!(recreated.is_fullscreen());
        assert_eq!(
            recreated.toggle_mode(800, 600, &cfg).unwrap(),
            PresentationMode::Windowed
        );
        assert_eq!(window_rect(hwnd).unwrap(), custom_rect);

        recreated.restore().unwrap();
        destroy_window(hwnd);
    }
}
