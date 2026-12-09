//! Win32 calls made by the game can see virtual coordinates. Calls originating in other
//! modules, including our renderer, and explicit original calls use the physical APIs.
use std::ffi::CStr;
use std::ops::Range;
use std::sync::OnceLock;

use parking_lot::Mutex;
use retour::{Function, GenericDetour};
use windows::core::{Error, Owned, Result, BOOL, HSTRING, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    E_FAIL, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::HDC;
use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GetModuleHandleW, GetProcAddress, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_PIN,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::{DLGPROC, DLGTEMPLATE};

use super::hotpatch::HotpatchSite;
use crate::window::{bound_hwnd, hooks, is_scaling_active};

mod geometry_import;
mod road_rash_text;
pub use road_rash_text::prepare_road_rash_text;

struct GameImages {
    executable: Range<usize>,
    poq_graphics: Option<Range<usize>>,
}

impl GameImages {
    fn contains(&self, caller: usize, allow_poq_graphics: bool) -> bool {
        self.executable.contains(&caller)
            || (allow_poq_graphics
                && self
                    .poq_graphics
                    .as_ref()
                    .is_some_and(|image| image.contains(&caller)))
    }
}

static GAME_IMAGES: OnceLock<GameImages> = OnceLock::new();
static INSTALL: Mutex<()> = Mutex::new(());
static GAME_CLIENT_TO_SCREEN: OnceLock<ClientToScreen::Proc> = OnceLock::new();
static GAME_SCREEN_TO_CLIENT: OnceLock<ScreenToClient::Proc> = OnceLock::new();
static GAME_GET_WINDOW_RECT: OnceLock<GetWindowRect::Proc> = OnceLock::new();
static GAME_GET_CLIENT_RECT: OnceLock<GetClientRect::Proc> = OnceLock::new();
static GAME_GET_CURSOR_POS: OnceLock<GetCursorPos::Proc> = OnceLock::new();
static GAME_SET_CURSOR_POS: OnceLock<SetCursorPos::Proc> = OnceLock::new();
static GAME_WINDOW_FROM_POINT: OnceLock<WindowFromPoint::Proc> = OnceLock::new();
static GAME_SET_WINDOW_POS: OnceLock<SetWindowPos::Proc> = OnceLock::new();
static GAME_MOVE_WINDOW: OnceLock<MoveWindow::Proc> = OnceLock::new();
static GAME_SET_WINDOW_LONG_A: OnceLock<SetWindowLongA::Proc> = OnceLock::new();
static GAME_SET_WINDOW_LONG_W: OnceLock<SetWindowLongW::Proc> = OnceLock::new();

fn install_game_geometry_imports(module: HMODULE) {
    let exe = std::env::current_exe().ok();
    let name = exe.as_deref().and_then(std::path::Path::file_name);
    if !name.is_some_and(|name| {
        ["gamemd.exe", "gamemd-spawn.exe", "ra2md.exe"]
            .iter()
            .any(|exe| name.eq_ignore_ascii_case(exe))
    }) {
        return;
    }

    // The game combines window geometry, coordinate conversions, and cursor queries
    // across battlefield blits, battle menus, and hover tooltips (ToolTipManager calls
    // GetCursorPos followed by ScreenToClient). All of these imports must share one
    // coordinate space even when a USER32 export cannot be hotpatched or is reached
    // via an AppCompat shim.
    // SAFETY: Each callback and saved function slot use the ABI of the named import.
    unsafe {
        install_game_geometry_import(
            module,
            c"ClientToScreen",
            &GAME_CLIENT_TO_SCREEN,
            game_client_to_screen as ClientToScreen::Proc,
        );
        install_game_geometry_import(
            module,
            c"ScreenToClient",
            &GAME_SCREEN_TO_CLIENT,
            game_screen_to_client as ScreenToClient::Proc,
        );
        install_game_geometry_import(
            module,
            c"GetWindowRect",
            &GAME_GET_WINDOW_RECT,
            game_get_window_rect as GetWindowRect::Proc,
        );
        install_game_geometry_import(
            module,
            c"GetClientRect",
            &GAME_GET_CLIENT_RECT,
            game_get_client_rect as GetClientRect::Proc,
        );
        install_game_geometry_import(
            module,
            c"GetCursorPos",
            &GAME_GET_CURSOR_POS,
            game_get_cursor_pos as GetCursorPos::Proc,
        );
        install_game_geometry_import(
            module,
            c"SetCursorPos",
            &GAME_SET_CURSOR_POS,
            game_set_cursor_pos as SetCursorPos::Proc,
        );
        install_game_geometry_import(
            module,
            c"WindowFromPoint",
            &GAME_WINDOW_FROM_POINT,
            game_window_from_point as WindowFromPoint::Proc,
        );
        install_game_geometry_import(
            module,
            c"SetWindowPos",
            &GAME_SET_WINDOW_POS,
            game_set_window_pos as SetWindowPos::Proc,
        );
        install_game_geometry_import(
            module,
            c"MoveWindow",
            &GAME_MOVE_WINDOW,
            game_move_window as MoveWindow::Proc,
        );
        install_game_geometry_import(
            module,
            c"SetWindowLongA",
            &GAME_SET_WINDOW_LONG_A,
            game_set_window_long_a as SetWindowLongA::Proc,
        );
        install_game_geometry_import(
            module,
            c"SetWindowLongW",
            &GAME_SET_WINDOW_LONG_W,
            game_set_window_long_w as SetWindowLongW::Proc,
        );
    }
}

/// The name must identify an import with the ABI of the supplied callback.
unsafe fn install_game_geometry_import<F: Function>(
    module: HMODULE,
    name: &CStr,
    original: &OnceLock<F>,
    callback: F,
) {
    let result = (|| -> Result<bool> {
        let Some(slot) = geometry_import::find(module, name)? else {
            return Ok(false);
        };
        pin_image(callback.to_ptr())?;
        // SAFETY: The validated import's ABI matches the caller-supplied function type.
        let physical = unsafe { F::from_ptr(slot.original()) };
        original.set(physical).map_err(|_| E_FAIL)?;
        // SAFETY: The replacement matches this import and its module has been pinned.
        unsafe { slot.install(callback.to_ptr())? };
        Ok(true)
    })();
    let name = name.to_string_lossy();
    let message = match result {
        Ok(true) => format!("Game {name} import installed"),
        Ok(false) => format!("Game {name} import not found"),
        Err(error) => format!("installing game {name} import: {error}"),
    };
    crate::compat::log_msg(&message);
}

unsafe extern "system" fn game_client_to_screen(hwnd: HWND, pt: *mut POINT) -> BOOL {
    // The bound window's logical origin is already known before the game sets its display mode.
    if !pt.is_null() && is_scaling_active() && bound_hwnd() == Some(hwnd) {
        return BOOL(1);
    }
    let physical = *GAME_CLIENT_TO_SCREEN
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::client_to_screen_or(hwnd, pt, physical) }
}

unsafe extern "system" fn game_screen_to_client(hwnd: HWND, pt: *mut POINT) -> BOOL {
    let physical = *GAME_SCREEN_TO_CLIENT
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::screen_to_client_or(hwnd, pt, physical) }
}

unsafe extern "system" fn game_get_window_rect(hwnd: HWND, rect: *mut RECT) -> BOOL {
    let physical = *GAME_GET_WINDOW_RECT
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::get_window_rect_or(hwnd, rect, physical) }
}

unsafe extern "system" fn game_get_client_rect(hwnd: HWND, rect: *mut RECT) -> BOOL {
    let physical = *GAME_GET_CLIENT_RECT
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::get_client_rect_or(hwnd, rect, physical) }
}

unsafe extern "system" fn game_get_cursor_pos(pt: *mut POINT) -> BOOL {
    let physical = *GAME_GET_CURSOR_POS
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::get_cursor_pos_or(pt, physical) }
}

unsafe extern "system" fn game_set_cursor_pos(x: i32, y: i32) -> BOOL {
    let physical = *GAME_SET_CURSOR_POS
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::set_cursor_pos_or(x, y, physical) }
}

unsafe extern "system" fn game_window_from_point(point: POINT) -> HWND {
    let physical = *GAME_WINDOW_FROM_POINT
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::window_from_point_or(point, physical) }
}

unsafe extern "system" fn game_set_window_pos(
    hwnd: HWND,
    insert_after: HWND,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
) -> BOOL {
    let physical = *GAME_SET_WINDOW_POS
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::set_window_pos_or(hwnd, insert_after, x, y, cx, cy, flags, physical) }
}

unsafe extern "system" fn game_move_window(
    hwnd: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    repaint: BOOL,
) -> BOOL {
    let physical = *GAME_MOVE_WINDOW
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::move_window_or(hwnd, x, y, width, height, repaint, physical) }
}

unsafe extern "system" fn game_set_window_long_a(hwnd: HWND, index: i32, new_long: i32) -> i32 {
    let physical = *GAME_SET_WINDOW_LONG_A
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::set_window_long_or(hwnd, index, new_long, physical) }
}

unsafe extern "system" fn game_set_window_long_w(hwnd: HWND, index: i32, new_long: i32) -> i32 {
    let physical = *GAME_SET_WINDOW_LONG_W
        .get()
        .expect("published before replacing the import");
    // SAFETY: The original import and this callback have the same Win32 ABI.
    unsafe { hooks::set_window_long_or(hwnd, index, new_long, physical) }
}

fn module_image(module: HMODULE) -> Result<Range<usize>> {
    let info = super::module_info(module)?;
    let base = info.lpBaseOfDll as usize;
    Ok(base..base.checked_add(info.SizeOfImage as usize).ok_or(E_FAIL)?)
}

fn poq_graphics_image() -> Option<Range<usize>> {
    let executable = std::env::current_exe().ok()?;
    if !executable.file_name()?.eq_ignore_ascii_case("Poq.exe") {
        return None;
    }
    let path = HSTRING::from(executable.with_file_name("Gfx3D.dll").as_path());
    // SAFETY: The HSTRING supplies a terminated path. Poq.exe imports this DLL for its lifetime.
    let module = unsafe { GetModuleHandleW(PCWSTR(path.as_ptr())) }.ok()?;
    module_image(module).ok()
}

fn pin_image(address: *const ()) -> Result<()> {
    let mut module = HMODULE::default();
    // SAFETY: FROM_ADDRESS uses the address only to identify the containing DLL.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(address.cast()),
            &mut module,
        )
    }
}

fn flush_code() -> Result<()> {
    // SAFETY: A null address flushes the current process's instruction cache.
    unsafe { FlushInstructionCache(GetCurrentProcess(), None, 0) }
}

struct Prepared<F: Function> {
    module: Option<Owned<HMODULE>>,
    site: HotpatchSite,
    physical: GenericDetour<F>,
    padding: GenericDetour<F>,
}

struct Hook<F: Function> {
    site: HotpatchSite,
    physical: F,
    padding: GenericDetour<F>,
}

impl<F: Function> Hook<F> {
    fn prepare_padding(&self) -> Result<()> {
        if self.padding.is_enabled() {
            return Ok(());
        }
        self.site.verify_padding()?;
        // SAFETY: This detour writes only the five unreachable padding bytes.
        // The public entry still executes its original first instruction.
        unsafe { self.padding.enable() }.map_err(|e| Error::new(E_FAIL, e.to_string()))
    }
}

impl<F: Function> Prepared<F> {
    /// The resolved SDK export and dispatch must both have exactly F's ABI.
    unsafe fn new(
        module: PCWSTR,
        name: PCSTR,
        dispatch: F,
        regions: &mut Vec<Range<usize>>,
    ) -> Result<Option<Self>> {
        // SAFETY: The system DLL is already imported by ddraw, and both names are static strings.
        let target =
            unsafe { GetProcAddress(GetModuleHandleW(module)?, name) }.ok_or(E_FAIL)? as *const ();
        let mut owner = HMODULE::default();
        // SAFETY: Acquire a reference to the actual owner, which may be a forwarded export.
        let owner = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                PCWSTR(target.cast()),
                &mut owner,
            )?;
            Owned::new(owner)
        };
        // SAFETY: The owned reference keeps this export live and the caller supplied its ABI.
        unsafe { Self::from_export(target, Some(owner), dispatch, regions) }
    }

    /// The caller must keep the export loaded when no module reference is supplied.
    unsafe fn from_export(
        target: *const (),
        owner: Option<Owned<HMODULE>>,
        dispatch: F,
        regions: &mut Vec<Range<usize>>,
    ) -> Result<Option<Self>> {
        // SAFETY: This is a live SDK export. Inspect checks the hotpatch layout
        // and readable span for retour's decoder before either detour is constructed.
        let Some(site) = (unsafe { HotpatchSite::inspect(target as usize)? }) else {
            return Ok(None);
        };
        let range = site.padding()..site.relocated_end();
        if regions
            .iter()
            .any(|other| other.start < range.end && range.start < other.end)
        {
            return Err(Error::new(E_FAIL, "Overlapping Win32 hotpatch sites"));
        }
        regions.push(range);
        let error = |e: retour::Error| Error::new(E_FAIL, e.to_string());
        // SAFETY: Both typed detours dispatch with F's ABI. The real entry is used only
        // to relocate its original instructions; only the reserved padding detour is enabled.
        unsafe {
            let physical = GenericDetour::new(F::from_ptr(target), dispatch).map_err(error)?;
            let padding = GenericDetour::new(F::from_ptr(site.padding() as *const ()), dispatch)
                .map_err(error)?;
            Ok(Some(Self {
                module: owner,
                site,
                physical,
                padding,
            }))
        }
    }

    fn commit(self) -> Hook<F> {
        // SAFETY: retour's trampoline has exactly the ABI of the original export.
        let physical = unsafe { F::from_ptr(self.physical.trampoline() as *const ()) };
        // Keep the executable trampoline alive for the process lifetime. Discard its
        // unused entry patcher before publishing the hotpatch; it must never edit that entry.
        std::mem::forget(self.physical);
        std::mem::forget(self.module);
        Hook {
            site: self.site,
            physical,
            padding: self.padding,
        }
    }
}

// Keep all callbacks in physical passthrough until the complete batch succeeds.
fn publish_sites(sites: &[(&str, Option<&HotpatchSite>, usize)]) -> Result<()> {
    let supported = || {
        sites
            .iter()
            .filter_map(|&(name, site, dispatch)| site.map(|s| (name, s, dispatch)))
    };
    flush_code()?;
    for (name, site, dispatch) in supported() {
        site.verify_prepared(dispatch)
            .map_err(|e| Error::new(e.code(), format!("{name}: {e}")))?;
    }
    for (name, site, _) in supported() {
        // SAFETY: All padding jumps and original trampolines have been verified and flushed.
        if let Err(error) = unsafe { site.publish() } {
            for (_, prepared, _) in supported().rev() {
                if let Err(rollback) = prepared.restore() {
                    crate::compat::log_msg(&format!("restoring Win32 entry: {rollback}"));
                }
            }
            return Err(Error::new(error.code(), format!("{name}: {error}")));
        }
    }
    crate::compat::log_msg(&format!("Win32 hooks installed: {}", supported().count()));
    Ok(())
}

macro_rules! win32_hooks {
    ($( $dll:literal $api:ident($($arg:ident: $ty:ty),*) -> $ret:ty; )+) => {
        $(
            mod $api {
                use super::*;
                pub(super) type Proc = unsafe extern "system" fn($($ty),*) -> $ret;
                #[link(name = $dll)]
                unsafe extern "system" {
                    #[link_name = stringify!($api)]
                    pub(super) fn imported($($arg: $ty),*) -> $ret;
                }

                extern "system" fn select(caller: usize) -> Proc {
                    // POQ computes its DirectDraw blit destination in Gfx3D.dll.
                    let allow_poq_graphics = matches!(stringify!($api), "GetClientRect" | "ClientToScreen");
                    if GAME_IMAGES.get().is_some_and(|images| images.contains(caller, allow_poq_graphics)) && bound_hwnd().is_some() {
                        hooks::$api
                    } else {
                        super::$api
                    }
                }

                // Capture the immediate caller before a Rust prologue can change the stack.
                // select pops its one stdcall argument. The tail call preserves the original
                // return address and every argument, including structures passed by value.
                #[unsafe(naked)]
                pub(super) unsafe extern "system" fn dispatch($(_: $ty),*) -> $ret {
                    core::arch::naked_asm!("push dword ptr [esp]", "call {select}", "jmp eax", select = sym select);
                }
            }

            pub(crate) unsafe extern "system" fn $api($($arg: $ty),*) -> $ret {
                let physical = HOOKS.get().and_then(|h| h.$api.as_ref())
                    .map_or($api::imported as $api::Proc, |hook| hook.physical);
                // SAFETY: The caller supplies the arguments required by this Win32 API.
                unsafe { physical($($arg),*) }
            }
        )+

        struct Hooks { $( $api: Option<Hook<$api::Proc>>, )+ }
        static HOOKS: OnceLock<Hooks> = OnceLock::new();

        impl Hooks {
            fn prepare() -> Result<Self> {
                let mut regions = Vec::new();
                $(
                    let $api = if stringify!($api) != "mciSendCommandA" || crate::window::movie::is_classic_road_rash() {
                        // SAFETY: The SDK declarations above define the ABI of these named Win32 exports.
                        let hook = unsafe {
                            Prepared::new(
                                windows::core::w!($dll),
                                PCSTR(concat!(stringify!($api), "\0").as_ptr()),
                                $api::dispatch as $api::Proc,
                                &mut regions,
                            )
                        }.map_err(|e| Error::new(e.code(), format!("{}: {e}", stringify!($api))))?;
                        if hook.is_none() {
                            crate::compat::log_msg(concat!(stringify!($api), ": no compatible Win32 hotpatch site; passing through"));
                        }
                        hook
                    } else {
                        None
                    };
                )+
                // A modal call or another thread can outlive a binding and even FreeLibrary.
                if !regions.is_empty() {
                    pin_image(ensure_installed as *const ())?;
                    flush_code()?;
                }
                Ok(Self { $( $api: $api.map(Prepared::commit), )+ })
            }

            fn install(&self) -> Result<()> {
                $(
                    if let Some(hook) = &self.$api {
                        hook.prepare_padding().map_err(|e| Error::new(e.code(), format!("{}: {e}", stringify!($api))))?;
                    }
                )+
                publish_sites(&[$((
                    stringify!($api), self.$api.as_ref().map(|h| &h.site), $api::dispatch as *const () as usize
                )),+])
            }
        }
    };
}

win32_hooks! {
    "winmm" mciSendCommandA(device: u32, msg: u32, flags: usize, params: usize) -> u32;
    "user32" GetClientRect(hwnd: HWND, rect: *mut RECT) -> BOOL;
    "user32" GetWindowRect(hwnd: HWND, rect: *mut RECT) -> BOOL;
    "user32" GetSystemMetrics(index: i32) -> i32;
    "user32" ClientToScreen(hwnd: HWND, pt: *mut POINT) -> BOOL;
    "user32" ScreenToClient(hwnd: HWND, pt: *mut POINT) -> BOOL;
    "user32" GetCursorPos(pt: *mut POINT) -> BOOL;
    "user32" SetCursorPos(x: i32, y: i32) -> BOOL;
    "user32" ClipCursor(rect: *const RECT) -> BOOL;
    "user32" GetClipCursor(rect: *mut RECT) -> BOOL;
    "user32" WindowFromPoint(point: POINT) -> HWND;
    "user32" SetWindowPos(hwnd: HWND, insert_after: HWND, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> BOOL;
    "user32" BringWindowToTop(hwnd: HWND) -> BOOL;
    "user32" SetForegroundWindow(hwnd: HWND) -> BOOL;
    "user32" MoveWindow(hwnd: HWND, x: i32, y: i32, width: i32, height: i32, repaint: BOOL) -> BOOL;
    "user32" SetWindowLongA(hwnd: HWND, index: i32, new_long: i32) -> i32;
    "user32" SetWindowLongW(hwnd: HWND, index: i32, new_long: i32) -> i32;
    "gdi32" GetDeviceCaps(hdc: HDC, index: i32) -> i32;
    "user32" SendMessageA(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
    "user32" SendMessageW(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
    "user32" CreateDialogParamA(hinst: HINSTANCE, template_name: PCSTR, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> HWND;
    "user32" CreateDialogIndirectParamA(hinst: HINSTANCE, template: *const DLGTEMPLATE, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> HWND;
    "user32" DialogBoxParamA(hinst: HINSTANCE, template_name: PCSTR, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> isize;
    "user32" DialogBoxIndirectParamA(hinst: HINSTANCE, template: *const DLGTEMPLATE, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> isize;
}

/// Install once, outside the loader lock. Bind/unbind only changes the virtualization policy.
pub fn ensure_installed() -> Result<()> {
    let _guard = INSTALL.lock();
    if GAME_IMAGES.get().is_some() {
        return Ok(());
    }
    let module = super::current_module_handle()?;
    let images = GameImages {
        executable: module_image(module)?,
        poq_graphics: poq_graphics_image(),
    };
    if HOOKS.get().is_none() {
        let hooks = Hooks::prepare()?;
        // Publish every original trampoline before internal callers can use any of them.
        let _ = HOOKS.set(hooks);
    }
    HOOKS
        .get()
        .expect("hooks prepared under install lock")
        .install()?;
    install_game_geometry_imports(module);
    let _ = GAME_IMAGES.set(images);
    Ok(())
}
