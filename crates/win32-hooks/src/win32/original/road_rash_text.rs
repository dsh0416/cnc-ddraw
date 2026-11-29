//! Classic Road Rash stores each text pool's single-byte allocation size in its language DLL.
use std::path::Path;
use std::sync::OnceLock;

use windows::core::{s, w, Result};
use windows::Win32::Foundation::{E_FAIL, HINSTANCE};
use windows::Win32::Globalization::{GetCPInfo, CPINFO, CP_ACP};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use super::{flush_code, Hook, Prepared};
use crate::win32::module_path_at;

type LoadString = unsafe extern "system" fn(HINSTANCE, u32, *mut u8, i32) -> i32;

struct LanguagePool {
    hook: Hook<LoadString>,
    max_char_size: u32,
}

static POOL: OnceLock<LanguagePool> = OnceLock::new();

/// Called only during static process attachment, before the game's WinMain.
pub fn prepare_road_rash_text() -> Result<()> {
    if !crate::window::movie::is_classic_road_rash() {
        return Ok(());
    }
    let mut info = CPINFO::default();
    // SAFETY: CP_ACP names the active ANSI code page and info is writable.
    unsafe { GetCPInfo(CP_ACP, &mut info)? };
    if info.MaxCharSize <= 1 {
        return Ok(());
    }
    // USER32 is statically imported by both the game and ddraw. Use its existing
    // mapping without acquiring or releasing a DLL reference under the loader lock.
    // SAFETY: Both names are terminated and LoadString has the SDK export's ABI.
    let prepared = unsafe {
        let target = GetProcAddress(GetModuleHandleW(w!("user32.dll"))?, s!("LoadStringA"))
            .ok_or(E_FAIL)? as *const ();
        Prepared::from_export(target, None, load_string as LoadString, &mut Vec::new())?
    };
    if let Some(prepared) = prepared {
        let pool = POOL.get_or_init(|| LanguagePool {
            hook: prepared.commit(),
            max_char_size: info.MaxCharSize,
        });
        pool.hook.prepare_padding()?;
        flush_code()?;
        pool.hook
            .site
            .verify_prepared(load_string as *const () as usize)?;
        // SAFETY: The dispatcher and trampoline remain live through process exit.
        unsafe { pool.hook.site.publish()? };
    }
    Ok(())
}

fn is_language_dll(path: &Path) -> bool {
    // The game's data can be on a different drive from Roadrash.exe.
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name.eq_ignore_ascii_case("Text"))
        && path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("dll"))
        && path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
}

fn expanded_header(bytes: &[u8], max_char_size: u32) -> Option<String> {
    let (size, count) = std::str::from_utf8(bytes).ok()?.split_once(' ')?;
    let size: u32 = size.parse().ok()?;
    let count: u32 = count.parse().ok()?;
    if size < count || !(1..1000).contains(&count) {
        return None;
    }
    let expanded = size.checked_mul(max_char_size)?;
    let header = format!("{expanded} {count}");
    (expanded <= i32::MAX as u32 && header.len() < 16).then_some(header)
}

unsafe extern "system" fn load_string(
    instance: HINSTANCE,
    id: u32,
    buf: *mut u8,
    size: i32,
) -> i32 {
    let pool = POOL.get().expect("published LoadStringA hook");
    // SAFETY: Forward the caller's LoadStringA arguments unchanged.
    let len = unsafe { (pool.hook.physical)(instance, id, buf, size) };
    // Each of the game's three tables starts with "byte_capacity entry_count".
    // Its loader reads just the header into a 16-byte buffer, then fetches the
    // actual strings using the remaining pool size and the normal Windows ACP.
    if !matches!(id, 0 | 1000 | 2000) || size != 16 || !(1..16).contains(&len) || buf.is_null() {
        return len;
    }
    if !module_path_at(instance.0).is_some_and(|p| is_language_dll(&p)) {
        return len;
    }
    // SAFETY: LoadStringA wrote len bytes into the caller's 16-byte buffer.
    let bytes = unsafe { std::slice::from_raw_parts(buf, len as usize) };
    let Some(header) = expanded_header(bytes, pool.max_char_size) else {
        return len;
    };
    // SAFETY: The new header plus its terminator fits in the original buffer.
    unsafe {
        buf.copy_from_nonoverlapping(header.as_ptr(), header.len());
        buf.add(header.len()).write(0);
    }
    header.len() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retail_menu_pool_fits_multibyte_text() {
        // ENU's 49,835-byte text pool requires 49,876 bytes on code page 936.
        assert_eq!(
            expanded_header(b"49835 985", 2).as_deref(),
            Some("99670 985")
        );
        assert!(expanded_header(b"Thrash Mode", 2).is_none());
        assert!(expanded_header(b"2147483647 985", 4).is_none());
        assert!(is_language_dll(Path::new(r"D:\TEXT\enu.dll")));
        assert!(!is_language_dll(Path::new(r"C:\Road Rash\enu.dll")));
    }
}
