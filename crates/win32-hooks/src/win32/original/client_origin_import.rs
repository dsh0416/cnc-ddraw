//! Finds and redirects the game executable's USER32!ClientToScreen import.

use std::sync::atomic::{AtomicUsize, Ordering};

use object::pe::{ImageImportDescriptor, ImageThunkData32, IMAGE_DIRECTORY_ENTRY_IMPORT};
use object::read::pe::ImageThunkData;
use object::{pod, LittleEndian as LE};
use windows::core::{Error, Result};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, HMODULE};
use windows::Win32::System::Memory::{
    VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_IMAGE,
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_PROTECTION_FLAGS,
    PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows::Win32::System::ProcessStatus::MODULEINFO;

use crate::win32::hotpatch_image::{image_directory, read_image};
use crate::win32::{current_module_handle, module_info};

use super::ClientToScreen::Proc;

pub(super) struct Slot {
    address: usize,
    original: Proc,
}

pub(super) fn find(module: HMODULE) -> Result<Option<Slot>> {
    if module != current_module_handle()? {
        return Err(E_INVALIDARG.into());
    }
    let info = module_info(module)?;
    Ok(find_slot(&info))
}

fn find_slot(info: &MODULEINFO) -> Option<Slot> {
    let imports = image_directory(info, IMAGE_DIRECTORY_ENTRY_IMPORT)?;
    let bytes = read_image(
        info,
        imports.virtual_address.get(LE),
        imports.size.get(LE) as usize,
    )?;
    let descriptor_count = bytes.len() / size_of::<ImageImportDescriptor>();
    let (descriptors, _) =
        pod::slice_from_bytes::<ImageImportDescriptor>(&bytes, descriptor_count).ok()?;
    let user32 = descriptors
        .iter()
        .take_while(|descriptor| !descriptor.is_null())
        .find(|descriptor| {
            let name = b"user32.dll\0";
            read_image(info, descriptor.name.get(LE), name.len())
                .is_some_and(|bytes| bytes.eq_ignore_ascii_case(name))
        })?;
    let lookup_rva = user32.original_first_thunk.get(LE);
    let iat_rva = user32.first_thunk.get(LE);
    if lookup_rva == 0 || iat_rva == 0 {
        return None;
    }
    let thunk_size = size_of::<ImageThunkData32>();
    let name = b"ClientToScreen\0";
    let mut offset = 0u32;
    loop {
        let lookup_bytes = read_image(info, lookup_rva.checked_add(offset)?, thunk_size)?;
        let (thunk, _) = pod::from_bytes::<ImageThunkData32>(&lookup_bytes).ok()?;
        if !thunk.is_ordinal() && thunk.address() == 0 {
            return None;
        }
        // An import-by-name entry starts with a two-byte hint before the string.
        if !thunk.is_ordinal()
            && read_image(info, thunk.address().checked_add(2)?, name.len())
                .is_some_and(|bytes| bytes == name)
        {
            let slot_rva = iat_rva.checked_add(offset)?;
            let pointer_bytes = read_image(info, slot_rva, size_of::<usize>())?;
            let original = usize::from_le_bytes(pointer_bytes.as_slice().try_into().ok()?);
            let address = (info.lpBaseOfDll as usize).checked_add(slot_rva as usize)?;
            if original == 0 || !address.is_multiple_of(align_of::<AtomicUsize>()) {
                return None;
            }
            // SAFETY: The loader resolved this named import with the USER32!ClientToScreen ABI.
            let original = unsafe { std::mem::transmute::<usize, Proc>(original) };
            return Some(Slot { address, original });
        }
        offset = offset.checked_add(thunk_size as u32)?;
    }
}

impl Slot {
    pub(super) fn original(&self) -> Proc {
        self.original
    }

    pub(super) fn install(self, replacement: Proc) -> Result<()> {
        let slot = self.address as *mut usize;
        let len = size_of::<usize>();
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: This queries the current process's owned buffer for the live executable IAT.
        let count = unsafe {
            VirtualQuery(
                Some(slot.cast()),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if count != size_of::<MEMORY_BASIC_INFORMATION>()
            || info.State != MEM_COMMIT
            || info.Type != MEM_IMAGE
        {
            return Err(Error::new(E_FAIL, "ClientToScreen import no longer mapped"));
        }
        let writable = match info.Protect {
            PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY => PAGE_READWRITE,
            PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY => {
                PAGE_EXECUTE_READWRITE
            }
            _ => {
                return Err(Error::new(
                    E_FAIL,
                    "ClientToScreen import has invalid protection",
                ))
            }
        };
        let mut previous = PAGE_PROTECTION_FLAGS::default();
        // SAFETY: The validated, aligned slot lies in a single page of the permanent main image.
        unsafe { VirtualProtect(slot.cast(), len, writable, &mut previous)? };
        // SAFETY: The pointer-sized slot is aligned and writable until its protection is restored.
        let swapped = unsafe { AtomicUsize::from_ptr(slot) }.compare_exchange(
            self.original as usize,
            replacement as usize,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        let mut discarded = PAGE_PROTECTION_FLAGS::default();
        // SAFETY: Restore the protection returned by the successful change on this same slot.
        unsafe { VirtualProtect(slot.cast(), len, previous, &mut discarded)? };
        swapped
            .map(|_| ())
            .map_err(|_| Error::new(E_FAIL, "ClientToScreen import changed before installation"))
    }
}
