//! Thin Win32 ABI hook stubs, host WndProc subclassing, and WH_GETMESSAGE installation.
//! Hook decisions live in `hook_logic`. Calls to the physical Win32 APIs use `win32::original`.
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::core::{BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{DEVMODEA, DEVMODEW, ENUM_CURRENT_SETTINGS, HDC};
use windows::Win32::System::LibraryLoader::{
    FindResourceA, LoadResource, LockResource, SizeofResource,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CallWindowProcA, CallWindowProcW, GetWindowLongA, GetWindowLongW,
    SetWindowsHookExW, UnhookWindowsHookEx, CB_GETDROPPEDCONTROLRECT, DLGPROC, DLGTEMPLATE,
    GWLP_WNDPROC, HHOOK, MSG, RT_DIALOG, WH_GETMESSAGE, WINDOWPLACEMENT, WNDPROC,
};

use crate::win32::geometry::is_window;
use crate::win32::hwnd::{def_window_proc_a, def_window_proc_w, is_unicode, kill_timer};
use crate::win32::{original, system_dpi, AtomicHwnd};

use super::dialog_template::FontPatch;
use super::hook_logic::{self, ShowWindowDecision, SubclassAction};
pub(crate) use super::movie::{mciSendCommandA, mci_send_command_a_or};
use super::{bound_hwnd, FLUSH_TIMER_ID};

static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static SUBCLASSED_HWND: AtomicHwnd = AtomicHwnd::new();
static SUBCLASSED_UNICODE: AtomicBool = AtomicBool::new(false);
static GETMSG_HOOK: AtomicIsize = AtomicIsize::new(0);
static ACTIVATE_PASSED: AtomicBool = AtomicBool::new(false);
static ACTIVATEAPP_PASSED: AtomicBool = AtomicBool::new(false);
static ALT_WAS_DOWN: AtomicBool = AtomicBool::new(false);

pub(crate) fn subclassed_hwnd() -> Option<HWND> {
    SUBCLASSED_HWND.load()
}

pub(crate) unsafe extern "system" fn GetClientRect(hwnd: HWND, rect: *mut RECT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_client_rect_or(hwnd, rect, original::GetClientRect) }
}

pub(crate) unsafe fn get_client_rect_or(
    hwnd: HWND,
    rect: *mut RECT,
    physical: unsafe extern "system" fn(HWND, *mut RECT) -> BOOL,
) -> BOOL {
    if !rect.is_null() {
        if let Some(value) = hook_logic::virtual_window_rect(hwnd, false) {
            // SAFETY: Caller passed a non-null writable RECT pointer per Win32 GetClientRect.
            unsafe { rect.write(value) };
            return BOOL(1);
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 GetClientRect.
    unsafe { physical(hwnd, rect) }
}

pub(crate) unsafe extern "system" fn GetWindowRect(hwnd: HWND, rect: *mut RECT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_window_rect_or(hwnd, rect, original::GetWindowRect) }
}

pub(crate) unsafe fn get_window_rect_or(
    hwnd: HWND,
    rect: *mut RECT,
    physical: unsafe extern "system" fn(HWND, *mut RECT) -> BOOL,
) -> BOOL {
    if !rect.is_null() {
        if let Some(value) = hook_logic::virtual_window_rect(hwnd, true) {
            // SAFETY: Caller passed a non-null writable RECT pointer per Win32 GetWindowRect.
            unsafe { rect.write(value) };
            return BOOL(1);
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 GetWindowRect.
    unsafe { physical(hwnd, rect) }
}

pub(crate) unsafe extern "system" fn GetSystemMetrics(index: i32) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_system_metrics_or(index, original::GetSystemMetrics) }
}

pub(crate) unsafe fn get_system_metrics_or(
    index: i32,
    physical: unsafe extern "system" fn(i32) -> i32,
) -> i32 {
    hook_logic::virtual_system_metrics(index).unwrap_or_else(|| {
        // SAFETY: Forwarding unchanged ABI arguments to Win32 GetSystemMetrics.
        unsafe { physical(index) }
    })
}

pub(crate) unsafe extern "system" fn ClientToScreen(hwnd: HWND, pt: *mut POINT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { client_to_screen_or(hwnd, pt, original::ClientToScreen) }
}

pub(crate) unsafe fn client_to_screen_or(
    hwnd: HWND,
    pt: *mut POINT,
    physical: unsafe extern "system" fn(HWND, *mut POINT) -> BOOL,
) -> BOOL {
    if !pt.is_null() {
        // SAFETY: Caller passed a valid, initialized mutable POINT per Win32 ClientToScreen.
        let point = unsafe { &mut *pt };
        if let Some(ok) = hook_logic::virtual_client_to_screen(hwnd, point) {
            return BOOL::from(ok);
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 ClientToScreen.
    unsafe { physical(hwnd, pt) }
}

pub(crate) unsafe extern "system" fn ScreenToClient(hwnd: HWND, pt: *mut POINT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { screen_to_client_or(hwnd, pt, original::ScreenToClient) }
}

pub(crate) unsafe fn screen_to_client_or(
    hwnd: HWND,
    pt: *mut POINT,
    physical: unsafe extern "system" fn(HWND, *mut POINT) -> BOOL,
) -> BOOL {
    if !pt.is_null() {
        // SAFETY: Caller passed a valid, initialized mutable POINT per Win32 ScreenToClient.
        let point = unsafe { &mut *pt };
        if let Some(ok) = hook_logic::virtual_screen_to_client(hwnd, point) {
            return BOOL::from(ok);
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 ScreenToClient.
    unsafe { physical(hwnd, pt) }
}

pub(crate) unsafe extern "system" fn GetCursorPos(pt: *mut POINT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_cursor_pos_or(pt, original::GetCursorPos) }
}

pub(crate) unsafe fn get_cursor_pos_or(
    pt: *mut POINT,
    physical: unsafe extern "system" fn(*mut POINT) -> BOOL,
) -> BOOL {
    if pt.is_null() {
        return BOOL(0);
    }
    if let Some(pos) = hook_logic::virtual_cursor_pos() {
        let Some(pos) = pos else {
            return BOOL(0);
        };
        // SAFETY: Caller passed a non-null writable POINT pointer per Win32 GetCursorPos.
        unsafe { pt.write(pos) };
        return BOOL(1);
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 GetCursorPos.
    unsafe { physical(pt) }
}

pub(crate) unsafe extern "system" fn SetCursorPos(x: i32, y: i32) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { set_cursor_pos_or(x, y, original::SetCursorPos) }
}

pub(crate) unsafe fn set_cursor_pos_or(
    x: i32,
    y: i32,
    physical: unsafe extern "system" fn(i32, i32) -> BOOL,
) -> BOOL {
    if let Some(ok) = hook_logic::set_virtual_cursor_pos(x, y) {
        return BOOL::from(ok);
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 SetCursorPos.
    unsafe { physical(x, y) }
}

pub(crate) unsafe extern "system" fn ClipCursor(rect: *const RECT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { clip_cursor_or(rect, original::ClipCursor) }
}

pub(crate) unsafe fn clip_cursor_or(
    rect: *const RECT,
    physical: unsafe extern "system" fn(*const RECT) -> BOOL,
) -> BOOL {
    // SAFETY: Caller passes either NULL or a valid readable RECT per Win32 ClipCursor.
    let rect_ref = unsafe { rect.as_ref() };
    BOOL::from(hook_logic::clip_virtual_cursor_with(rect_ref, |r| {
        // SAFETY: Forwarding validated optional RECT pointer to Win32 ClipCursor.
        unsafe { physical(r.map_or(std::ptr::null(), std::ptr::from_ref)).as_bool() }
    }))
}

pub(crate) unsafe extern "system" fn GetClipCursor(rect: *mut RECT) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_clip_cursor_or(rect, original::GetClipCursor) }
}

pub(crate) unsafe fn get_clip_cursor_or(
    rect: *mut RECT,
    physical: unsafe extern "system" fn(*mut RECT) -> BOOL,
) -> BOOL {
    if !rect.is_null() {
        if let Some(value) = hook_logic::virtual_clip_cursor() {
            // SAFETY: Caller passed a non-null writable RECT pointer per Win32 GetClipCursor.
            unsafe { rect.write(value) };
            return BOOL(1);
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 GetClipCursor.
    unsafe { physical(rect) }
}

pub(crate) unsafe extern "system" fn WindowFromPoint(point: POINT) -> HWND {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { window_from_point_or(point, original::WindowFromPoint) }
}

pub(crate) unsafe fn window_from_point_or(
    point: POINT,
    physical: unsafe extern "system" fn(POINT) -> HWND,
) -> HWND {
    hook_logic::virtual_window_from_point(point).unwrap_or_else(|| {
        // SAFETY: Forwarding unchanged ABI arguments to Win32 WindowFromPoint.
        unsafe { physical(point) }
    })
}

pub(crate) unsafe extern "system" fn SetWindowPos(
    hwnd: HWND,
    insert_after: HWND,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        set_window_pos_or(
            hwnd,
            insert_after,
            x,
            y,
            cx,
            cy,
            flags,
            original::SetWindowPos,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn set_window_pos_or(
    hwnd: HWND,
    insert_after: HWND,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
    physical: unsafe extern "system" fn(HWND, HWND, i32, i32, i32, i32, u32) -> BOOL,
) -> BOOL {
    BOOL::from(hook_logic::handle_set_window_pos_with(
        hwnd,
        insert_after,
        x,
        y,
        cx,
        cy,
        flags,
        |hwnd, insert_after, x, y, cx, cy, flags| {
            // SAFETY: Forwarding validated ABI arguments to Win32 SetWindowPos.
            unsafe { physical(hwnd, insert_after, x, y, cx, cy, flags).as_bool() }
        },
    ))
}

pub(crate) unsafe extern "system" fn BringWindowToTop(hwnd: HWND) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { bring_window_to_top_or(hwnd, original::BringWindowToTop) }
}

pub(crate) unsafe fn bring_window_to_top_or(
    hwnd: HWND,
    physical: unsafe extern "system" fn(HWND) -> BOOL,
) -> BOOL {
    BOOL::from(hook_logic::handle_bring_window_to_top_with(hwnd, |h| {
        // SAFETY: Forwarding unchanged ABI arguments to Win32 BringWindowToTop.
        unsafe { physical(h).as_bool() }
    }))
}

pub(crate) unsafe extern "system" fn SetForegroundWindow(hwnd: HWND) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { set_foreground_window_or(hwnd, original::SetForegroundWindow) }
}

pub(crate) unsafe fn set_foreground_window_or(
    hwnd: HWND,
    physical: unsafe extern "system" fn(HWND) -> BOOL,
) -> BOOL {
    BOOL::from(hook_logic::handle_set_foreground_window_with(hwnd, |h| {
        // SAFETY: Forwarding unchanged ABI arguments to Win32 SetForegroundWindow.
        unsafe { physical(h).as_bool() }
    }))
}

pub(crate) unsafe extern "system" fn MoveWindow(
    hwnd: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    repaint: BOOL,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { move_window_or(hwnd, x, y, width, height, repaint, original::MoveWindow) }
}

pub(crate) unsafe fn move_window_or(
    hwnd: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    repaint: BOOL,
    physical: unsafe extern "system" fn(HWND, i32, i32, i32, i32, BOOL) -> BOOL,
) -> BOOL {
    BOOL::from(hook_logic::handle_move_window_with(
        hwnd,
        x,
        y,
        width,
        height,
        repaint.as_bool(),
        |hwnd, x, y, width, height, repaint| {
            // SAFETY: Forwarding validated ABI arguments to Win32 MoveWindow.
            unsafe { physical(hwnd, x, y, width, height, BOOL::from(repaint)).as_bool() }
        },
    ))
}

pub(crate) unsafe extern "system" fn SetWindowLongA(hwnd: HWND, index: i32, new_long: i32) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { set_window_long_or(hwnd, index, new_long, original::SetWindowLongA) }
}

pub(crate) unsafe extern "system" fn SetWindowLongW(hwnd: HWND, index: i32, new_long: i32) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { set_window_long_or(hwnd, index, new_long, original::SetWindowLongW) }
}

pub(crate) unsafe fn set_window_long_or(
    hwnd: HWND,
    index: i32,
    new_long: i32,
    physical: unsafe extern "system" fn(HWND, i32, i32) -> i32,
) -> i32 {
    if let Some(prev) = hook_logic::blocked_window_long(hwnd, index, new_long) {
        return prev;
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 SetWindowLongA/W.
    unsafe { physical(hwnd, index, new_long) }
}

pub(crate) unsafe extern "system" fn ShowWindow(hwnd: HWND, cmd: i32) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { show_window_or(hwnd, cmd, original::ShowWindow) }
}

pub(crate) unsafe fn show_window_or(
    hwnd: HWND,
    cmd: i32,
    physical: unsafe extern "system" fn(HWND, i32) -> BOOL,
) -> BOOL {
    match hook_logic::handle_show_window(hwnd, cmd) {
        ShowWindowDecision::Block(was_visible) => BOOL::from(was_visible),
        ShowWindowDecision::Forward(next_cmd) => {
            // SAFETY: Forwarding validated ABI arguments to Win32 ShowWindow.
            unsafe { physical(hwnd, next_cmd) }
        }
    }
}

pub(crate) unsafe extern "system" fn GetWindowPlacement(
    hwnd: HWND,
    placement: *mut WINDOWPLACEMENT,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_window_placement_or(hwnd, placement, original::GetWindowPlacement) }
}

pub(crate) unsafe fn get_window_placement_or(
    hwnd: HWND,
    placement: *mut WINDOWPLACEMENT,
    physical: unsafe extern "system" fn(HWND, *mut WINDOWPLACEMENT) -> BOOL,
) -> BOOL {
    // SAFETY: Forwarding unchanged ABI arguments to Win32 GetWindowPlacement.
    let ok = unsafe { physical(hwnd, placement) };
    if ok.as_bool() && !placement.is_null() {
        // SAFETY: Physical GetWindowPlacement succeeded on the caller's writable WINDOWPLACEMENT.
        let value = unsafe { &mut *placement };
        hook_logic::virtual_window_placement(hwnd, value);
    }
    ok
}

pub(crate) unsafe extern "system" fn SetWindowPlacement(
    hwnd: HWND,
    placement: *const WINDOWPLACEMENT,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { set_window_placement_or(hwnd, placement, original::SetWindowPlacement) }
}

pub(crate) unsafe fn set_window_placement_or(
    hwnd: HWND,
    placement: *const WINDOWPLACEMENT,
    physical: unsafe extern "system" fn(HWND, *const WINDOWPLACEMENT) -> BOOL,
) -> BOOL {
    if hook_logic::should_block_set_window_placement(hwnd) {
        return BOOL(1);
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 SetWindowPlacement.
    unsafe { physical(hwnd, placement) }
}

pub(crate) unsafe extern "system" fn EnumDisplaySettingsA(
    device_name: PCSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEA,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        enum_display_settings_a_or(
            device_name,
            mode_num,
            dev_mode,
            original::EnumDisplaySettingsA,
        )
    }
}

pub(crate) unsafe fn enum_display_settings_a_or(
    device_name: PCSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEA,
    physical: unsafe extern "system" fn(PCSTR, u32, *mut DEVMODEA) -> BOOL,
) -> BOOL {
    // SAFETY: Forwarding unchanged ABI arguments to Win32 EnumDisplaySettingsA.
    let ok = unsafe { physical(device_name, mode_num, dev_mode) };
    if ok.as_bool()
        && device_name.is_null()
        && mode_num == ENUM_CURRENT_SETTINGS.0
        && !dev_mode.is_null()
    {
        if let Some((w, h, bpp)) = hook_logic::virtual_display_mode() {
            // SAFETY: Physical EnumDisplaySettingsA succeeded on the caller's writable DEVMODEA.
            let mode = unsafe { &mut *dev_mode };
            mode.dmPelsWidth = w;
            mode.dmPelsHeight = h;
            if bpp > 0 {
                mode.dmBitsPerPel = bpp;
            }
        }
    }
    ok
}

pub(crate) unsafe extern "system" fn EnumDisplaySettingsW(
    device_name: PCWSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEW,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        enum_display_settings_w_or(
            device_name,
            mode_num,
            dev_mode,
            original::EnumDisplaySettingsW,
        )
    }
}

pub(crate) unsafe fn enum_display_settings_w_or(
    device_name: PCWSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEW,
    physical: unsafe extern "system" fn(PCWSTR, u32, *mut DEVMODEW) -> BOOL,
) -> BOOL {
    // SAFETY: Forwarding unchanged ABI arguments to Win32 EnumDisplaySettingsW.
    let ok = unsafe { physical(device_name, mode_num, dev_mode) };
    if ok.as_bool()
        && device_name.is_null()
        && mode_num == ENUM_CURRENT_SETTINGS.0
        && !dev_mode.is_null()
    {
        if let Some((w, h, bpp)) = hook_logic::virtual_display_mode() {
            // SAFETY: Physical EnumDisplaySettingsW succeeded on the caller's writable DEVMODEW.
            let mode = unsafe { &mut *dev_mode };
            mode.dmPelsWidth = w;
            mode.dmPelsHeight = h;
            if bpp > 0 {
                mode.dmBitsPerPel = bpp;
            }
        }
    }
    ok
}

pub(crate) unsafe extern "system" fn EnumDisplaySettingsExA(
    device_name: PCSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEA,
    flags: u32,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        enum_display_settings_ex_a_or(
            device_name,
            mode_num,
            dev_mode,
            flags,
            original::EnumDisplaySettingsExA,
        )
    }
}

pub(crate) unsafe fn enum_display_settings_ex_a_or(
    device_name: PCSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEA,
    flags: u32,
    physical: unsafe extern "system" fn(PCSTR, u32, *mut DEVMODEA, u32) -> BOOL,
) -> BOOL {
    // SAFETY: Forwarding unchanged ABI arguments to Win32 EnumDisplaySettingsExA.
    let ok = unsafe { physical(device_name, mode_num, dev_mode, flags) };
    if ok.as_bool()
        && device_name.is_null()
        && mode_num == ENUM_CURRENT_SETTINGS.0
        && !dev_mode.is_null()
    {
        if let Some((w, h, bpp)) = hook_logic::virtual_display_mode() {
            // SAFETY: Physical EnumDisplaySettingsExA succeeded on the caller's writable DEVMODEA.
            let mode = unsafe { &mut *dev_mode };
            mode.dmPelsWidth = w;
            mode.dmPelsHeight = h;
            if bpp > 0 {
                mode.dmBitsPerPel = bpp;
            }
        }
    }
    ok
}

pub(crate) unsafe extern "system" fn EnumDisplaySettingsExW(
    device_name: PCWSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEW,
    flags: u32,
) -> BOOL {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        enum_display_settings_ex_w_or(
            device_name,
            mode_num,
            dev_mode,
            flags,
            original::EnumDisplaySettingsExW,
        )
    }
}

pub(crate) unsafe fn enum_display_settings_ex_w_or(
    device_name: PCWSTR,
    mode_num: u32,
    dev_mode: *mut DEVMODEW,
    flags: u32,
    physical: unsafe extern "system" fn(PCWSTR, u32, *mut DEVMODEW, u32) -> BOOL,
) -> BOOL {
    // SAFETY: Forwarding unchanged ABI arguments to Win32 EnumDisplaySettingsExW.
    let ok = unsafe { physical(device_name, mode_num, dev_mode, flags) };
    if ok.as_bool()
        && device_name.is_null()
        && mode_num == ENUM_CURRENT_SETTINGS.0
        && !dev_mode.is_null()
    {
        if let Some((w, h, bpp)) = hook_logic::virtual_display_mode() {
            // SAFETY: Physical EnumDisplaySettingsExW succeeded on the caller's writable DEVMODEW.
            let mode = unsafe { &mut *dev_mode };
            mode.dmPelsWidth = w;
            mode.dmPelsHeight = h;
            if bpp > 0 {
                mode.dmBitsPerPel = bpp;
            }
        }
    }
    ok
}

pub(crate) unsafe extern "system" fn ChangeDisplaySettingsA(
    dev_mode: *const DEVMODEA,
    flags: u32,
) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { change_display_settings_a_or(dev_mode, flags, original::ChangeDisplaySettingsA) }
}

pub(crate) unsafe fn change_display_settings_a_or(
    dev_mode: *const DEVMODEA,
    flags: u32,
    physical: unsafe extern "system" fn(*const DEVMODEA, u32) -> i32,
) -> i32 {
    if hook_logic::should_block_change_display_settings() {
        return 0;
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 ChangeDisplaySettingsA.
    unsafe { physical(dev_mode, flags) }
}

pub(crate) unsafe extern "system" fn ChangeDisplaySettingsW(
    dev_mode: *const DEVMODEW,
    flags: u32,
) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { change_display_settings_w_or(dev_mode, flags, original::ChangeDisplaySettingsW) }
}

pub(crate) unsafe fn change_display_settings_w_or(
    dev_mode: *const DEVMODEW,
    flags: u32,
    physical: unsafe extern "system" fn(*const DEVMODEW, u32) -> i32,
) -> i32 {
    if hook_logic::should_block_change_display_settings() {
        return 0;
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 ChangeDisplaySettingsW.
    unsafe { physical(dev_mode, flags) }
}

pub(crate) unsafe extern "system" fn ChangeDisplaySettingsExA(
    device_name: PCSTR,
    dev_mode: *const DEVMODEA,
    hwnd: HWND,
    flags: u32,
    lparam: *const c_void,
) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        change_display_settings_ex_a_or(
            device_name,
            dev_mode,
            hwnd,
            flags,
            lparam,
            original::ChangeDisplaySettingsExA,
        )
    }
}

pub(crate) unsafe fn change_display_settings_ex_a_or(
    device_name: PCSTR,
    dev_mode: *const DEVMODEA,
    hwnd: HWND,
    flags: u32,
    lparam: *const c_void,
    physical: unsafe extern "system" fn(PCSTR, *const DEVMODEA, HWND, u32, *const c_void) -> i32,
) -> i32 {
    if hook_logic::should_block_change_display_settings() {
        return 0;
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 ChangeDisplaySettingsExA.
    unsafe { physical(device_name, dev_mode, hwnd, flags, lparam) }
}

pub(crate) unsafe extern "system" fn ChangeDisplaySettingsExW(
    device_name: PCWSTR,
    dev_mode: *const DEVMODEW,
    hwnd: HWND,
    flags: u32,
    lparam: *const c_void,
) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        change_display_settings_ex_w_or(
            device_name,
            dev_mode,
            hwnd,
            flags,
            lparam,
            original::ChangeDisplaySettingsExW,
        )
    }
}

pub(crate) unsafe fn change_display_settings_ex_w_or(
    device_name: PCWSTR,
    dev_mode: *const DEVMODEW,
    hwnd: HWND,
    flags: u32,
    lparam: *const c_void,
    physical: unsafe extern "system" fn(PCWSTR, *const DEVMODEW, HWND, u32, *const c_void) -> i32,
) -> i32 {
    if hook_logic::should_block_change_display_settings() {
        return 0;
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 ChangeDisplaySettingsExW.
    unsafe { physical(device_name, dev_mode, hwnd, flags, lparam) }
}

pub(crate) unsafe extern "system" fn GetDeviceCaps(hdc: HDC, index: i32) -> i32 {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { get_device_caps_or(hdc, index, original::GetDeviceCaps) }
}

pub(crate) unsafe fn get_device_caps_or(
    hdc: HDC,
    index: i32,
    physical: unsafe extern "system" fn(HDC, i32) -> i32,
) -> i32 {
    hook_logic::virtual_device_caps(index).unwrap_or_else(|| {
        // SAFETY: Forwarding unchanged ABI arguments to Win32 GetDeviceCaps.
        unsafe { physical(hdc, index) }
    })
}

pub(crate) unsafe extern "system" fn SendMessageA(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { send_message_or(hwnd, msg, wparam, lparam, original::SendMessageA) }
}

pub(crate) unsafe extern "system" fn SendMessageW(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe { send_message_or(hwnd, msg, wparam, lparam, original::SendMessageW) }
}

pub(crate) unsafe fn send_message_or(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    physical: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> LRESULT {
    // SAFETY: Forwarding unchanged ABI arguments to Win32 SendMessageA/W.
    let result = unsafe { physical(hwnd, msg, wparam, lparam) };
    if result.0 != 0 && msg == CB_GETDROPPEDCONTROLRECT && lparam.0 != 0 {
        // SAFETY: Per Win32 CB_GETDROPPEDCONTROLRECT, a non-zero return means `lparam` points
        // to the caller's initialized writable RECT filled with screen coordinates.
        let rect = unsafe { &mut *(lparam.0 as *mut RECT) };
        hook_logic::map_dropped_control_rect(hwnd, rect);
    }
    result
}

// Win32 requires a DWORD-aligned template. The indirect caller may leave padding
// uninitialized, so copy it as raw storage and only read actual template fields.
type DialogStorage = Vec<MaybeUninit<u32>>;

/// # Safety
/// The source must be readable through `len` bytes and `patch` must describe that source.
unsafe fn copy_patched_template(
    src: *const u8,
    len: usize,
    patch: FontPatch,
) -> Option<DialogStorage> {
    let words = len.div_ceil(4);
    let mut out = DialogStorage::new();
    out.try_reserve_exact(words).ok()?;
    out.resize_with(words, MaybeUninit::uninit);
    let dst = out.as_mut_ptr().cast::<u8>();
    // SAFETY: The destination spans at least `len` bytes, is freshly allocated,
    // and the parser located a full point-size word within the source.
    unsafe {
        std::ptr::copy_nonoverlapping(src, dst, len);
        dst.add(patch.offset)
            .cast::<u16>()
            .write_unaligned(patch.point_size);
    }
    Some(out)
}

/// # Safety
/// The module and resource identifier must satisfy the `FindResourceA` contract.
unsafe fn load_and_patch_dialog_resource(
    hinst: HINSTANCE,
    template_name: PCSTR,
) -> Option<DialogStorage> {
    let dpi = system_dpi();
    if dpi <= 96 || bound_hwnd().is_none() {
        return None;
    }
    // SAFETY: Resource handles come from the caller's live module and `LockResource` returns
    // `SizeofResource` initialized bytes valid for the duration of this call.
    unsafe {
        let hmod = if hinst.0.is_null() {
            None
        } else {
            Some(HMODULE(hinst.0))
        };
        let hres = FindResourceA(hmod, template_name, PCSTR(RT_DIALOG.0 as *const u8)).ok()?;
        let size = SizeofResource(hmod, hres) as usize;
        if size == 0 || size > isize::MAX as usize {
            return None;
        }
        let hglob = LoadResource(hmod, hres).ok()?;
        let ptr = LockResource(hglob) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let patch = FontPatch::from_bytes(std::slice::from_raw_parts(ptr, size), dpi)?;
        copy_patched_template(ptr, size, patch)
    }
}

/// # Safety
/// Win32 passes no length. The indirect-dialog caller must supply one complete
/// `DLGTEMPLATE` or `DLGTEMPLATEEX` that remains readable and stable during the call.
unsafe fn patch_dialog_indirect_ptr(tpl: *const DLGTEMPLATE) -> Option<DialogStorage> {
    let dpi = system_dpi();
    if dpi <= 96 || bound_hwnd().is_none() || tpl.is_null() {
        return None;
    }
    let raw = tpl.cast::<u8>();
    // SAFETY: The parser requests only initialized structural words at their
    // documented offsets in the caller's valid template, never alignment padding.
    let patch = FontPatch::parse(None, dpi, |offset| unsafe {
        raw.add(offset).cast::<u16>().read_unaligned()
    })?;
    // SAFETY: `patch.len` was computed over the live template starting at `raw`.
    unsafe { copy_patched_template(raw, patch.len, patch) }
}

pub(crate) unsafe extern "system" fn CreateDialogParamA(
    hinst: HINSTANCE,
    template_name: PCSTR,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
) -> HWND {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        create_dialog_param_a_or(
            hinst,
            template_name,
            parent,
            dlg_proc,
            init_param,
            original::CreateDialogParamA,
        )
    }
}

pub(crate) unsafe fn create_dialog_param_a_or(
    hinst: HINSTANCE,
    template_name: PCSTR,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
    physical: unsafe extern "system" fn(HINSTANCE, PCSTR, HWND, DLGPROC, LPARAM) -> HWND,
) -> HWND {
    // SAFETY: Forwarding the caller's valid module and dialog resource identifier.
    if let Some(patched) = unsafe { load_and_patch_dialog_resource(hinst, template_name) } {
        // SAFETY: `patched` is a DWORD-aligned, valid DLGTEMPLATE clone alive during the call.
        let hwnd = unsafe {
            original::CreateDialogIndirectParamA(
                hinst,
                patched.as_ptr().cast::<DLGTEMPLATE>(),
                parent,
                dlg_proc,
                init_param,
            )
        };
        if !hwnd.is_invalid() {
            return hwnd;
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 CreateDialogParamA.
    unsafe { physical(hinst, template_name, parent, dlg_proc, init_param) }
}

pub(crate) unsafe extern "system" fn CreateDialogIndirectParamA(
    hinst: HINSTANCE,
    template: *const DLGTEMPLATE,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
) -> HWND {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        create_dialog_indirect_param_a_or(
            hinst,
            template,
            parent,
            dlg_proc,
            init_param,
            original::CreateDialogIndirectParamA,
        )
    }
}

pub(crate) unsafe fn create_dialog_indirect_param_a_or(
    hinst: HINSTANCE,
    template: *const DLGTEMPLATE,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
    physical: unsafe extern "system" fn(
        HINSTANCE,
        *const DLGTEMPLATE,
        HWND,
        DLGPROC,
        LPARAM,
    ) -> HWND,
) -> HWND {
    // SAFETY: Caller supplies a valid indirect dialog template per Win32 contract.
    if let Some(patched) = unsafe { patch_dialog_indirect_ptr(template) } {
        // SAFETY: `patched` is a DWORD-aligned, valid DLGTEMPLATE clone alive during the call.
        let hwnd = unsafe {
            physical(
                hinst,
                patched.as_ptr().cast::<DLGTEMPLATE>(),
                parent,
                dlg_proc,
                init_param,
            )
        };
        if !hwnd.is_invalid() {
            return hwnd;
        }
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 CreateDialogIndirectParamA.
    unsafe { physical(hinst, template, parent, dlg_proc, init_param) }
}

pub(crate) unsafe extern "system" fn DialogBoxParamA(
    hinst: HINSTANCE,
    template_name: PCSTR,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
) -> isize {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        dialog_box_param_a_or(
            hinst,
            template_name,
            parent,
            dlg_proc,
            init_param,
            original::DialogBoxParamA,
        )
    }
}

pub(crate) unsafe fn dialog_box_param_a_or(
    hinst: HINSTANCE,
    template_name: PCSTR,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
    physical: unsafe extern "system" fn(HINSTANCE, PCSTR, HWND, DLGPROC, LPARAM) -> isize,
) -> isize {
    // SAFETY: Forwarding the caller's valid module and dialog resource identifier.
    if let Some(patched) = unsafe { load_and_patch_dialog_resource(hinst, template_name) } {
        // SAFETY: `patched` remains alive for the full modal lifetime of DialogBoxIndirectParamA.
        return unsafe {
            original::DialogBoxIndirectParamA(
                hinst,
                patched.as_ptr().cast::<DLGTEMPLATE>(),
                parent,
                dlg_proc,
                init_param,
            )
        };
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 DialogBoxParamA.
    unsafe { physical(hinst, template_name, parent, dlg_proc, init_param) }
}

pub(crate) unsafe extern "system" fn DialogBoxIndirectParamA(
    hinst: HINSTANCE,
    template: *const DLGTEMPLATE,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
) -> isize {
    // SAFETY: The original trampoline takes the same Win32 arguments.
    unsafe {
        dialog_box_indirect_param_a_or(
            hinst,
            template,
            parent,
            dlg_proc,
            init_param,
            original::DialogBoxIndirectParamA,
        )
    }
}

pub(crate) unsafe fn dialog_box_indirect_param_a_or(
    hinst: HINSTANCE,
    template: *const DLGTEMPLATE,
    parent: HWND,
    dlg_proc: DLGPROC,
    init_param: LPARAM,
    physical: unsafe extern "system" fn(
        HINSTANCE,
        *const DLGTEMPLATE,
        HWND,
        DLGPROC,
        LPARAM,
    ) -> isize,
) -> isize {
    // SAFETY: Caller supplies a valid indirect dialog template per Win32 contract.
    if let Some(patched) = unsafe { patch_dialog_indirect_ptr(template) } {
        // SAFETY: `patched` remains alive for the full modal lifetime of DialogBoxIndirectParamA.
        return unsafe {
            physical(
                hinst,
                patched.as_ptr().cast::<DLGTEMPLATE>(),
                parent,
                dlg_proc,
                init_param,
            )
        };
    }
    // SAFETY: Forwarding unchanged ABI arguments to Win32 DialogBoxIndirectParamA.
    unsafe { physical(hinst, template, parent, dlg_proc, init_param) }
}

unsafe extern "system" fn getmsg_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        // SAFETY: For WH_GETMESSAGE with `code >= 0`, Win32 guarantees `lparam` points to a mutable MSG.
        let msg = unsafe { &mut *(lparam.0 as *mut MSG) };
        hook_logic::rewrite_getmsg(msg);
    }
    let hook = HHOOK(GETMSG_HOOK.load(Ordering::Relaxed) as *mut c_void);
    // SAFETY: Forwarding to the next hook in the chain per WH_GETMESSAGE contract.
    unsafe { CallNextHookEx(Some(hook), code, wparam, lparam) }
}

unsafe extern "system" fn subclass_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let (forwarded_msg, forwarded_wparam, forwarded_lparam) =
        match hook_logic::handle_subclass_message(
            hwnd,
            msg,
            wparam,
            lparam,
            &ACTIVATE_PASSED,
            &ACTIVATEAPP_PASSED,
            &ALT_WAS_DOWN,
        ) {
            SubclassAction::Return(res) => return res,
            SubclassAction::DefWindowProc => {
                return if SUBCLASSED_UNICODE.load(Ordering::Relaxed) {
                    def_window_proc_w(hwnd, msg, wparam, lparam)
                } else {
                    def_window_proc_a(hwnd, msg, wparam, lparam)
                };
            }
            SubclassAction::Forward(lp) => (msg, wparam, lp),
            SubclassAction::ForwardMessage(m, wp, lp) => (m, wp, lp),
        };
    let prev_raw = ORIG_WNDPROC.load(Ordering::Relaxed);
    // SAFETY: `prev_raw` was returned by `SetWindowLong(GWLP_WNDPROC)` for this window and
    // is invoked through the matching Unicode/ANSI `CallWindowProc`.
    let prev: WNDPROC = unsafe { std::mem::transmute(prev_raw) };
    if SUBCLASSED_UNICODE.load(Ordering::Relaxed) {
        // SAFETY: Invoking the original window procedure with validated arguments.
        unsafe {
            CallWindowProcW(
                prev,
                hwnd,
                forwarded_msg,
                forwarded_wparam,
                forwarded_lparam,
            )
        }
    } else {
        // SAFETY: Invoking the original ANSI window procedure with validated arguments.
        unsafe {
            CallWindowProcA(
                prev,
                hwnd,
                forwarded_msg,
                forwarded_wparam,
                forwarded_lparam,
            )
        }
    }
}

pub(crate) fn install_getmsg_hook(tid: u32) {
    uninstall_getmsg_hook();
    if tid == 0 {
        return;
    }
    // SAFETY: `getmsg_hook` matches `HOOKPROC` and runs on thread `tid` until unhooked.
    if let Ok(hook) = unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(getmsg_hook), None, tid) } {
        GETMSG_HOOK.store(hook.0 as isize, Ordering::Relaxed);
    }
}

pub(crate) fn uninstall_getmsg_hook() {
    let raw = GETMSG_HOOK.swap(0, Ordering::Relaxed);
    if raw != 0 {
        // SAFETY: `raw` was returned by `SetWindowsHookExW` and swapped out exclusively.
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut c_void));
        }
    }
}

pub(crate) fn install_subclass(hwnd: HWND) {
    uninstall_subclass();
    if hwnd.is_invalid() || !is_window(hwnd) {
        return;
    }
    let unicode = is_unicode(hwnd);
    let new_proc = subclass_wndproc as *const () as usize as i32;
    // SAFETY: Replacing GWLP_WNDPROC with `subclass_wndproc` matching the window's encoding.
    let prev = unsafe {
        if unicode {
            let cur = GetWindowLongW(hwnd, GWLP_WNDPROC);
            if cur == new_proc || cur == 0 {
                return;
            }
            original::SetWindowLongW(hwnd, GWLP_WNDPROC.0, new_proc)
        } else {
            let cur = GetWindowLongA(hwnd, GWLP_WNDPROC);
            if cur == new_proc || cur == 0 {
                return;
            }
            original::SetWindowLongA(hwnd, GWLP_WNDPROC.0, new_proc)
        }
    };
    if prev != 0 {
        ORIG_WNDPROC.store(prev as isize, Ordering::Relaxed);
        SUBCLASSED_UNICODE.store(unicode, Ordering::Relaxed);
        SUBCLASSED_HWND.store(Some(hwnd));
        ACTIVATE_PASSED.store(false, Ordering::Relaxed);
        ACTIVATEAPP_PASSED.store(false, Ordering::Relaxed);
        ALT_WAS_DOWN.store(false, Ordering::Relaxed);
        hook_logic::reset_tracking();
    }
}

pub(crate) fn uninstall_subclass() {
    let Some(hwnd) = SUBCLASSED_HWND.swap(None) else {
        ORIG_WNDPROC.store(0, Ordering::Relaxed);
        return;
    };
    let prev = ORIG_WNDPROC.swap(0, Ordering::Relaxed);
    if prev == 0 || !is_window(hwnd) {
        return;
    }
    kill_timer(hwnd, FLUSH_TIMER_ID);
    let our_proc = subclass_wndproc as *const () as usize as i32;
    // SAFETY: Restores the original WNDPROC only if `subclass_wndproc` is still installed.
    unsafe {
        if SUBCLASSED_UNICODE.load(Ordering::Relaxed) {
            if GetWindowLongW(hwnd, GWLP_WNDPROC) == our_proc {
                let _ = original::SetWindowLongW(hwnd, GWLP_WNDPROC.0, prev as i32);
            }
        } else if GetWindowLongA(hwnd, GWLP_WNDPROC) == our_proc {
            let _ = original::SetWindowLongA(hwnd, GWLP_WNDPROC.0, prev as i32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::geometry::{map_rect, window_rect};
    use crate::win32::hwnd::{create_window_ex_w, destroy_window};
    use crate::window::dialog_template::tests::{build_ex_template, build_standard_template};
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateDialogIndirectParamA, SendMessageA, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_POPUP,
        WS_VISIBLE,
    };

    #[test]
    fn dropped_control_rect_cancels_host_window_offset() {
        let host = create_window_ex_w(
            Default::default(),
            w!("STATIC"),
            w!("host"),
            WS_OVERLAPPEDWINDOW,
            300,
            200,
            800,
            600,
            None,
            None,
        )
        .unwrap();
        let dialog = create_window_ex_w(
            Default::default(),
            w!("STATIC"),
            w!("dialog"),
            WS_POPUP,
            360,
            280,
            400,
            300,
            Some(host),
            None,
        )
        .unwrap();
        let combo = create_window_ex_w(
            Default::default(),
            w!("ComboBox"),
            w!(""),
            WS_CHILD | WS_VISIBLE,
            42,
            27,
            160,
            120,
            Some(dialog),
            None,
        )
        .unwrap();

        let mut combo_rc = RECT::default();
        // SAFETY: `combo` is a valid ComboBox HWND and `combo_rc` is a writable RECT.
        let res = unsafe {
            SendMessageA(
                combo,
                CB_GETDROPPEDCONTROLRECT,
                WPARAM(0),
                LPARAM(&mut combo_rc as *mut RECT as isize),
            )
        };
        assert_ne!(res.0, 0);

        hook_logic::map_dropped_control_rect_for_bound(host, combo, &mut combo_rc);
        let dlg_rc = map_rect(None, Some(host), window_rect(dialog).unwrap());
        destroy_window(dialog);
        destroy_window(host);

        assert_eq!(combo_rc.left - dlg_rc.left, 42);
        assert_eq!(combo_rc.top - dlg_rc.top, 27);
    }

    #[test]
    fn copy_patched_template_writes_scaled_point_size() {
        let std_tpl = build_standard_template(200, 100, 8, true);
        for (template, offset) in [(&std_tpl, 24), (&build_ex_template(8), 36)] {
            for (dpi, expected) in [(192, 4u16), (240, 3u16)] {
                let patch = FontPatch::from_bytes(template, dpi).unwrap();
                let mut expected_bytes = template.clone();
                expected_bytes[offset..offset + 2].copy_from_slice(&expected.to_le_bytes());
                // SAFETY: Both fixtures initialize every byte, including control padding.
                unsafe {
                    let copy =
                        copy_patched_template(template.as_ptr(), template.len(), patch).unwrap();
                    let bytes =
                        std::slice::from_raw_parts(copy.as_ptr().cast::<u8>(), template.len());
                    assert_eq!(bytes, expected_bytes);
                }
            }
        }
    }

    #[test]
    fn patched_dialog_keeps_96_dpi_pixel_dimensions() {
        crate::window::enable_dpi_awareness();
        let dpi = system_dpi();
        let raw = build_standard_template(200, 100, 8, false);
        let patched = FontPatch::from_bytes(&raw, dpi).map(|patch| {
            // SAFETY: `raw` is a complete initialized dialog template.
            unsafe { copy_patched_template(raw.as_ptr(), raw.len(), patch).unwrap() }
        });
        let template = patched
            .as_ref()
            .map_or(raw.as_ptr().cast(), |p| p.as_ptr().cast());
        // SAFETY: `template` points to a valid DWORD-aligned DLGTEMPLATE.
        let hwnd = unsafe { CreateDialogIndirectParamA(None, template, None, None, LPARAM(0)) }
            .expect("CreateDialogIndirectParamA should create patched dialog");
        let rc = super::super::client_rect(hwnd).unwrap();
        destroy_window(hwnd);
        // At 96 DPI, 200x100 DLU with 8pt MS Sans Serif is 300x163 px.
        assert!(
            (280..=320).contains(&rc.right) && (145..=180).contains(&rc.bottom),
            "unexpected patched dialog size {}x{} at {} DPI",
            rc.right,
            rc.bottom,
            dpi
        );
    }
}
