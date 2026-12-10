//! Win32 calls originating from the game executable (including through AppCompat shims) or
//! companion DLLs in the game directory see virtual coordinates and protected window state.
//! Calls originating in `ddraw.dll` itself, GPU drivers, or Windows internals use the physical APIs.
use std::ffi::{c_void, CStr};
use std::ops::Range;
use std::sync::OnceLock;

use parking_lot::{Mutex, RwLock};
use retour::{Function, GenericDetour};
use windows::core::{Error, Owned, Result, BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    E_FAIL, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{DEVMODEA, DEVMODEW, HDC};
use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GetModuleHandleW, GetProcAddress, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_PIN, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::{DLGPROC, DLGTEMPLATE, WINDOWPLACEMENT};

use super::hotpatch::HotpatchSite;
use crate::window::{bound_hwnd, hooks};

mod geometry_import;
mod road_rash_text;
pub use road_rash_text::prepare_road_rash_text;

#[derive(Default)]
struct ModuleCache {
    game_modules: Vec<Range<usize>>,
    other_modules: Vec<Range<usize>>,
}

struct ModuleClassifier {
    executable: Range<usize>,
    ddraw: Option<Range<usize>>,
    exe_dir_lower: Option<String>,
    cache: RwLock<ModuleCache>,
}

impl ModuleClassifier {
    fn new(exe_module: HMODULE) -> Result<Self> {
        let executable = module_image(exe_module)?;
        let ddraw_hmod = module_from_address(ensure_installed as *const ()).ok();
        let ddraw = ddraw_hmod
            .filter(|&h| h != exe_module)
            .and_then(|h| module_image(h).ok());
        let exe_dir_lower = std::env::current_exe().ok().and_then(|p| {
            p.parent()
                .map(|dir| dir.to_string_lossy().to_ascii_lowercase())
        });
        Ok(Self {
            executable,
            ddraw,
            exe_dir_lower,
            cache: RwLock::new(ModuleCache::default()),
        })
    }

    fn is_game_caller(&self, caller: usize) -> bool {
        if self.ddraw.as_ref().is_some_and(|r| r.contains(&caller)) {
            return false;
        }
        if self.executable.contains(&caller) {
            return true;
        }
        {
            let cache = self.cache.read();
            if cache.game_modules.iter().any(|r| r.contains(&caller)) {
                return true;
            }
            if cache.other_modules.iter().any(|r| r.contains(&caller)) {
                return false;
            }
        }
        self.classify_and_cache(caller)
    }

    fn classify_and_cache(&self, caller: usize) -> bool {
        let Ok(hmod) = module_from_address(caller as *const ()) else {
            return false;
        };
        let Ok(range) = module_image(hmod) else {
            return false;
        };
        let path = super::module_path_at(caller as *const c_void);
        let is_game = self.exe_dir_lower.as_deref().is_some_and(|exe_dir| {
            path.as_deref()
                .and_then(|p| p.parent())
                .map(|dir| dir.to_string_lossy().to_ascii_lowercase())
                .is_some_and(|dir| dir == exe_dir)
        });
        let mut cache = self.cache.write();
        let bucket = if is_game {
            &mut cache.game_modules
        } else {
            &mut cache.other_modules
        };
        if !bucket
            .iter()
            .any(|r| r.start == range.start && r.end == range.end)
        {
            bucket.push(range);
        }
        is_game
    }
}

static CLASSIFIER: OnceLock<ModuleClassifier> = OnceLock::new();
static INSTALL: Mutex<()> = Mutex::new(());

fn module_from_address(address: *const ()) -> Result<HMODULE> {
    let mut module = HMODULE::default();
    // SAFETY: FROM_ADDRESS | UNCHANGED_REFCOUNT resolves the containing loaded module without
    // modifying its reference count.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(address.cast()),
            &mut module,
        )?;
    }
    Ok(module)
}

fn module_image(module: HMODULE) -> Result<Range<usize>> {
    let info = super::module_info(module)?;
    let base = info.lpBaseOfDll as usize;
    Ok(base..base.checked_add(info.SizeOfImage as usize).ok_or(E_FAIL)?)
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

/// Installs an IAT redirect on the main executable for one named import.
///
/// # Safety
/// `dll` and `name` must identify an import with the exact Win32 ABI of `F`.
unsafe fn install_exe_import<F: Function>(
    module: HMODULE,
    dll: &CStr,
    name: &CStr,
    original: &OnceLock<F>,
    callback: F,
) -> bool {
    let result = (|| -> Result<Option<*const ()>> {
        let Some(slot) = geometry_import::find(module, dll, name)? else {
            return Ok(None);
        };
        pin_image(callback.to_ptr())?;
        let orig_ptr = slot.original();
        // SAFETY: The validated import's ABI matches the caller-supplied function type.
        let physical = unsafe { F::from_ptr(orig_ptr) };
        original.set(physical).map_err(|_| E_FAIL)?;
        // SAFETY: The replacement matches this import and its module has been pinned.
        unsafe { slot.install(callback.to_ptr())? };
        Ok(Some(orig_ptr))
    })();
    match result {
        Ok(Some(orig_ptr)) => {
            if crate::compat::log_enabled() {
                let owner = super::module_path_at(orig_ptr.cast())
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "<unknown>".to_string());
                crate::compat::log_msg(&format!(
                    "IAT hook installed: {}!{} (original target in {})",
                    dll.to_string_lossy(),
                    name.to_string_lossy(),
                    owner,
                ));
            }
            true
        }
        Ok(None) => false,
        Err(error) => {
            crate::compat::log_msg(&format!(
                "installing IAT hook {}!{}: {error}",
                dll.to_string_lossy(),
                name.to_string_lossy(),
            ));
            false
        }
    }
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
    ($( $dll:literal $api:ident => $or_fn:ident($($arg:ident: $ty:ty),*) -> $ret:ty; )+) => {
        $(
            mod $api {
                use super::*;
                pub(super) type Proc = unsafe extern "system" fn($($ty),*) -> $ret;
                pub(super) static IAT_ORIGINAL: OnceLock<Proc> = OnceLock::new();

                #[link(name = $dll)]
                unsafe extern "system" {
                    #[link_name = stringify!($api)]
                    pub(super) fn imported($($arg: $ty),*) -> $ret;
                }

                extern "system" fn select(caller: usize) -> Proc {
                    if CLASSIFIER.get().is_some_and(|c| c.is_game_caller(caller)) && bound_hwnd().is_some() {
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

                #[allow(clippy::too_many_arguments)]
                pub(super) unsafe extern "system" fn iat_entry($($arg: $ty),*) -> $ret {
                    let physical = *IAT_ORIGINAL
                        .get()
                        .expect("published before replacing the import");
                    if bound_hwnd().is_some() {
                        // SAFETY: The original import and this callback have the same Win32 ABI.
                        unsafe { hooks::$or_fn($($arg,)* physical) }
                    } else {
                        // SAFETY: Forwarding unchanged ABI arguments to the original import.
                        unsafe { physical($($arg),*) }
                    }
                }
            }

            #[allow(clippy::too_many_arguments)]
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
                            crate::compat::log_msg(concat!(stringify!($api), ": no compatible Win32 hotpatch site; relying on IAT hook"));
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

            fn install_exe_imports(module: HMODULE) -> usize {
                let mut installed = 0usize;
                $(
                    if stringify!($api) != "mciSendCommandA" || crate::window::movie::is_classic_road_rash() {
                        let dll = CStr::from_bytes_with_nul(concat!($dll, ".dll\0").as_bytes())
                            .expect("static DLL name");
                        let name = CStr::from_bytes_with_nul(concat!(stringify!($api), "\0").as_bytes())
                            .expect("static API name");
                        // SAFETY: Each callback and saved function slot match the Win32 ABI of `$dll!$api`.
                        if unsafe {
                            install_exe_import(
                                module,
                                dll,
                                name,
                                &$api::IAT_ORIGINAL,
                                $api::iat_entry as $api::Proc,
                            )
                        } {
                            installed += 1;
                        }
                    }
                )+
                installed
            }
        }
    };
}

win32_hooks! {
    "winmm" mciSendCommandA => mci_send_command_a_or(device: u32, msg: u32, flags: usize, params: usize) -> u32;
    "user32" GetClientRect => get_client_rect_or(hwnd: HWND, rect: *mut RECT) -> BOOL;
    "user32" GetWindowRect => get_window_rect_or(hwnd: HWND, rect: *mut RECT) -> BOOL;
    "user32" GetSystemMetrics => get_system_metrics_or(index: i32) -> i32;
    "user32" ClientToScreen => client_to_screen_or(hwnd: HWND, pt: *mut POINT) -> BOOL;
    "user32" ScreenToClient => screen_to_client_or(hwnd: HWND, pt: *mut POINT) -> BOOL;
    "user32" GetCursorPos => get_cursor_pos_or(pt: *mut POINT) -> BOOL;
    "user32" SetCursorPos => set_cursor_pos_or(x: i32, y: i32) -> BOOL;
    "user32" ClipCursor => clip_cursor_or(rect: *const RECT) -> BOOL;
    "user32" GetClipCursor => get_clip_cursor_or(rect: *mut RECT) -> BOOL;
    "user32" WindowFromPoint => window_from_point_or(point: POINT) -> HWND;
    "user32" SetWindowPos => set_window_pos_or(hwnd: HWND, insert_after: HWND, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> BOOL;
    "user32" BringWindowToTop => bring_window_to_top_or(hwnd: HWND) -> BOOL;
    "user32" SetForegroundWindow => set_foreground_window_or(hwnd: HWND) -> BOOL;
    "user32" MoveWindow => move_window_or(hwnd: HWND, x: i32, y: i32, width: i32, height: i32, repaint: BOOL) -> BOOL;
    "user32" SetWindowLongA => set_window_long_or(hwnd: HWND, index: i32, new_long: i32) -> i32;
    "user32" SetWindowLongW => set_window_long_or(hwnd: HWND, index: i32, new_long: i32) -> i32;
    "user32" ShowWindow => show_window_or(hwnd: HWND, cmd: i32) -> BOOL;
    "user32" GetWindowPlacement => get_window_placement_or(hwnd: HWND, placement: *mut WINDOWPLACEMENT) -> BOOL;
    "user32" SetWindowPlacement => set_window_placement_or(hwnd: HWND, placement: *const WINDOWPLACEMENT) -> BOOL;
    "user32" EnumDisplaySettingsA => enum_display_settings_a_or(device_name: PCSTR, mode_num: u32, dev_mode: *mut DEVMODEA) -> BOOL;
    "user32" EnumDisplaySettingsW => enum_display_settings_w_or(device_name: PCWSTR, mode_num: u32, dev_mode: *mut DEVMODEW) -> BOOL;
    "user32" EnumDisplaySettingsExA => enum_display_settings_ex_a_or(device_name: PCSTR, mode_num: u32, dev_mode: *mut DEVMODEA, flags: u32) -> BOOL;
    "user32" EnumDisplaySettingsExW => enum_display_settings_ex_w_or(device_name: PCWSTR, mode_num: u32, dev_mode: *mut DEVMODEW, flags: u32) -> BOOL;
    "user32" ChangeDisplaySettingsA => change_display_settings_a_or(dev_mode: *const DEVMODEA, flags: u32) -> i32;
    "user32" ChangeDisplaySettingsW => change_display_settings_w_or(dev_mode: *const DEVMODEW, flags: u32) -> i32;
    "user32" ChangeDisplaySettingsExA => change_display_settings_ex_a_or(device_name: PCSTR, dev_mode: *const DEVMODEA, hwnd: HWND, flags: u32, lparam: *const c_void) -> i32;
    "user32" ChangeDisplaySettingsExW => change_display_settings_ex_w_or(device_name: PCWSTR, dev_mode: *const DEVMODEW, hwnd: HWND, flags: u32, lparam: *const c_void) -> i32;
    "gdi32" GetDeviceCaps => get_device_caps_or(hdc: HDC, index: i32) -> i32;
    "user32" SendMessageA => send_message_or(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
    "user32" SendMessageW => send_message_or(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
    "user32" CreateDialogParamA => create_dialog_param_a_or(hinst: HINSTANCE, template_name: PCSTR, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> HWND;
    "user32" CreateDialogIndirectParamA => create_dialog_indirect_param_a_or(hinst: HINSTANCE, template: *const DLGTEMPLATE, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> HWND;
    "user32" DialogBoxParamA => dialog_box_param_a_or(hinst: HINSTANCE, template_name: PCSTR, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> isize;
    "user32" DialogBoxIndirectParamA => dialog_box_indirect_param_a_or(hinst: HINSTANCE, template: *const DLGTEMPLATE, parent: HWND, dlg_proc: DLGPROC, init_param: LPARAM) -> isize;
}

/// Install once, outside the loader lock. Bind/unbind only changes the virtualization policy.
pub fn ensure_installed() -> Result<()> {
    let _guard = INSTALL.lock();
    if CLASSIFIER.get().is_some() {
        return Ok(());
    }
    let module = super::current_module_handle()?;
    let classifier = ModuleClassifier::new(module)?;
    if crate::compat::log_enabled() {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<unknown>".to_string());
        let cfg = crate::config::get();
        crate::compat::log_msg(&format!(
            "hook init: exe={exe:?} dpi={} config=(windowed={} size={}x{} maintas={} noactivateapp={} singlecpu={})",
            super::system_dpi(),
            cfg.windowed,
            cfg.width,
            cfg.height,
            cfg.maintas,
            cfg.noactivateapp,
            cfg.singlecpu,
        ));
    }
    if HOOKS.get().is_none() {
        let hooks = Hooks::prepare()?;
        // Publish every original trampoline before internal callers can use any of them.
        let _ = HOOKS.set(hooks);
    }
    HOOKS
        .get()
        .expect("hooks prepared under install lock")
        .install()?;
    let iat_count = Hooks::install_exe_imports(module);
    crate::compat::log_msg(&format!("Win32 IAT hooks installed: {iat_count}"));
    let _ = CLASSIFIER.set(classifier);
    Ok(())
}
