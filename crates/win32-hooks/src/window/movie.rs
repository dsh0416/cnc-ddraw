//! Classic Road Rash directs MCI playback into its own 640x480 AVI popup.
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Media::Multimedia::{
    MCI_CLOSE, MCI_DGV_PUT_DESTINATION, MCI_DGV_RECT, MCI_DGV_RECT_PARMS, MCI_DGV_WINDOW_HWND,
    MCI_DGV_WINDOW_PARMSA, MCI_PUT, MCI_WAIT, MCI_WINDOW,
};
use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;

use super::overlay::position_road_rash_movie;
use super::{bound_hwnd, bound_thread_id};
use crate::win32::geometry::client_rect;
use crate::win32::hwnd::{class_name, style, window_thread_id, SendHwnd};
use crate::win32::original;

const PUT_DESTINATION: usize = (MCI_DGV_RECT | MCI_DGV_PUT_DESTINATION | MCI_WAIT) as usize;

#[derive(Clone, Copy)]
struct Movie {
    device: u32,
    hwnd: SendHwnd,
    logical_destination: Option<RECT>,
}

static MOVIE: Mutex<Option<Movie>> = Mutex::new(None);

pub(crate) fn is_classic_road_rash() -> bool {
    std::env::current_exe().is_ok_and(|exe| {
        exe.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("Roadrash.exe"))
    })
}

pub(super) fn active_window() -> Option<HWND> {
    MOVIE.lock().map(|movie| movie.hwnd.get())
}

pub(super) fn clear() {
    *MOVIE.lock() = None;
}

fn scaled_destination(logical: RECT, width: u32, height: u32) -> RECT {
    let scale = |value: i32, size: u32, basis: i64| {
        (i64::from(value) * i64::from(size) / basis).clamp(i32::MIN as i64, i32::MAX as i64) as i32
    };
    // MCI stores an origin and extents. right and bottom are width and height.
    RECT {
        left: scale(logical.left, width, 640),
        top: scale(logical.top, height, 480),
        right: scale(logical.right, width, 640),
        bottom: scale(logical.bottom, height, 480),
    }
}

fn put_destination(device: u32, rc: RECT) -> u32 {
    let params = MCI_DGV_RECT_PARMS { dwCallback: 0, rc };
    // SAFETY: The synchronous MCI_PUT takes a readable rectangle for this call's duration.
    unsafe {
        original::mciSendCommandA(device, MCI_PUT, PUT_DESTINATION, &raw const params as usize)
    }
}

pub(super) fn resize_destination(hwnd: HWND, width: u32, height: u32) {
    let movie = *MOVIE.lock();
    if let Some(movie) = movie.filter(|m| m.hwnd.get() == hwnd) {
        if let Some(rect) = movie.logical_destination {
            put_destination(movie.device, scaled_destination(rect, width, height));
        }
    }
}

pub(crate) unsafe extern "system" fn mciSendCommandA(
    device: u32,
    msg: u32,
    flags: usize,
    params: usize,
) -> u32 {
    // SAFETY: The original trampoline has the exact WinMM ABI.
    unsafe { mci_send_command_a_or(device, msg, flags, params, original::mciSendCommandA) }
}

pub(crate) unsafe fn mci_send_command_a_or(
    device: u32,
    msg: u32,
    flags: usize,
    params: usize,
    physical: unsafe extern "system" fn(u32, u32, usize, usize) -> u32,
) -> u32 {
    if msg == MCI_PUT && flags == PUT_DESTINATION && params != 0 {
        let movie = *MOVIE.lock();
        if let (Some(movie), Some(host)) = (movie.filter(|m| m.device == device), bound_hwnd()) {
            position_road_rash_movie(host, movie.hwnd.get());
            if let Ok(canvas) = client_rect(movie.hwnd.get()) {
                let width = canvas.right.max(1) as u32;
                let height = canvas.bottom.max(1) as u32;
                // SAFETY: MCI_DGV_RECT supplies an initialized RECT in the packed SDK structure.
                let logical = unsafe { (*(params as *const MCI_DGV_RECT_PARMS)).rc };
                let result = put_destination(device, scaled_destination(logical, width, height));
                if result == 0 {
                    if let Some(active) = MOVIE.lock().as_mut().filter(|m| m.hwnd == movie.hwnd) {
                        active.logical_destination = Some(logical);
                    }
                }
                return result;
            }
        }
    }

    // SAFETY: Forward the original caller's parameters with the exact WinMM ABI.
    let result = unsafe { physical(device, msg, flags, params) };
    if result == 0 && msg == MCI_WINDOW && flags & MCI_DGV_WINDOW_HWND as usize != 0 && params != 0
    {
        // SAFETY: MCI_DGV_WINDOW_HWND supplies the HWND member in the caller's packed block.
        let hwnd = unsafe { (*(params as *const MCI_DGV_WINDOW_PARMSA)).hWnd };
        let is_movie = window_thread_id(hwnd) == bound_thread_id()
            && style(hwnd) as u32 & WS_POPUP.0 != 0
            && class_name(hwnd).is_some_and(|name| name.eq_ignore_ascii_case("AVI Window"));
        let mut movie = MOVIE.lock();
        if is_movie {
            *movie = Some(Movie {
                device,
                hwnd: SendHwnd(hwnd),
                logical_destination: None,
            });
        } else if movie.is_some_and(|m| m.device == device) {
            *movie = None;
        }
    } else if result == 0 && msg == MCI_CLOSE {
        let mut movie = MOVIE.lock();
        if movie.is_some_and(|m| m.device == device || device == u32::MAX) {
            *movie = None;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movie_sizes_keep_their_logical_insets_and_extents() {
        let large = RECT {
            left: 0,
            top: 48,
            right: 640,
            bottom: 384,
        };
        let small = RECT {
            left: 160,
            top: 144,
            right: 320,
            bottom: 192,
        };
        assert_eq!(
            scaled_destination(large, 1440, 1080),
            RECT {
                left: 0,
                top: 108,
                right: 1440,
                bottom: 864
            }
        );
        assert_eq!(
            scaled_destination(small, 1440, 1080),
            RECT {
                left: 360,
                top: 324,
                right: 720,
                bottom: 432
            }
        );
    }
}
