// SPDX-License-Identifier: GPL-3.0-only
//! Shared DbgHelp symbol-name buffer for in-process and external reports.
//! SYMBOL_INFO_PACKAGEW.name is extra backing storage, not the start of the
//! returned name. DbgHelp writes at SYMBOL_INFOW.Name, including the bytes
//! before that extra storage.

use std::mem::{align_of, offset_of, size_of};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Diagnostics::Debug::{
    MAX_SYM_NAME, SYMBOL_INFO_PACKAGEW, SYMBOL_INFOW, SymFromAddrW,
};

const STORAGE_BYTES: usize = size_of::<SYMBOL_INFO_PACKAGEW>();
const NAME_OFFSET: usize =
    offset_of!(SYMBOL_INFO_PACKAGEW, si) + offset_of!(SYMBOL_INFOW, Name);
const NAME_CAPACITY: usize = MAX_SYM_NAME as usize + 1;

// The explicit initialized byte array preserves the bytes DbgHelp writes
// through the trailing Name[1] member, even across ABI padding. It also gives
// the FFI pointer provenance over the whole allocation, not just the header.
#[repr(C, align(8))]
struct SymbolStorage {
    bytes: [u8; STORAGE_BYTES],
}

const _: () = assert!(offset_of!(SYMBOL_INFO_PACKAGEW, si) == 0);
const _: () = assert!(align_of::<SymbolStorage>() >= align_of::<SYMBOL_INFOW>());
const _: () = assert!(NAME_OFFSET + NAME_CAPACITY * size_of::<u16>() <= STORAGE_BYTES);

impl SymbolStorage {
    fn new() -> Self {
        Self { bytes: [0; STORAGE_BYTES] }
    }

    fn name(&self, reported_length: u32) -> Option<String> {
        let length = reported_length as usize;
        if length == 0 || length > NAME_CAPACITY {
            return None;
        }
        let bytes = self.bytes.get(NAME_OFFSET..NAME_OFFSET + length * 2)?;
        let units = bytes.chunks_exact(2).map(|pair| {
            u16::from_le_bytes([pair[0], pair[1]])
        }).take_while(|unit| *unit != 0);
        let name: String = char::decode_utf16(units)
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        (!name.is_empty()).then_some(name)
    }
}

/// Resolve only an optional report label. If the native lookup or bounded
/// name decoding fails, the caller retains the raw module and RVA evidence.
pub(crate) fn symbol_name_from_address(process: HANDLE, address: usize) -> Option<String> {
    let mut storage = SymbolStorage::new();
    let symbol = storage.bytes.as_mut_ptr().cast::<SYMBOL_INFOW>();
    let mut displacement = 0u64;
    let name_len = unsafe {
        // The initialized buffer has the full PACKAGEW size/alignment.
        std::ptr::addr_of_mut!((*symbol).SizeOfStruct).write(size_of::<SYMBOL_INFOW>() as u32);
        std::ptr::addr_of_mut!((*symbol).MaxNameLen).write(NAME_CAPACITY as u32);
        SymFromAddrW(process, address as u64, Some(&mut displacement), symbol).ok()?;
        std::ptr::addr_of!((*symbol).NameLen).read()
    };
    let name = storage.name(name_len)?;
    Some(format!("{name}+0x{displacement:X}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &[u16]) -> SymbolStorage {
        let mut storage = SymbolStorage::new();
        for (i, unit) in name.iter().enumerate() {
            let start = NAME_OFFSET + i * 2;
            storage.bytes[start..start + 2].copy_from_slice(&unit.to_le_bytes());
        }
        storage
    }

    #[test]
    fn name_starts_at_header_trailing_member_not_package_extra_array() {
        // On both supported Windows targets the extra array follows the
        // initial Name element and ABI padding.
        assert!(NAME_OFFSET < offset_of!(SYMBOL_INFO_PACKAGEW, name));
        for name in ["abort", "terminate", "BaseThreadInitThunk", "中文🚀", "A"] {
            let units: Vec<u16> = name.encode_utf16().collect();
            let storage = fixture(&units);
            assert_eq!(storage.name(units.len() as u32).as_deref(), Some(name));
        }
    }

    #[test]
    fn reported_length_and_embedded_nul_are_bounded() {
        let storage = fixture(&[b'A' as u16, 0, b'B' as u16, 0]);
        assert_eq!(storage.name(3).as_deref(), Some("A"));
        assert_eq!(storage.name(0), None);
        assert_eq!(storage.name(u32::MAX), None);
        let largest = fixture(&vec![b'Z' as u16; NAME_CAPACITY]);
        assert_eq!(largest.name(NAME_CAPACITY as u32).unwrap().len(), NAME_CAPACITY);
        assert_eq!(fixture(&[0xd800]).name(1).as_deref(), Some("�"));
    }

    #[test]
    fn resolves_existing_system_export_in_own_test_process() {
        use windows::Win32::System::Diagnostics::Debug::{
            SymCleanup, SymGetOptions, SymInitializeW, SymSetOptions,
            SYMOPT_DEFERRED_LOADS, SYMOPT_FAIL_CRITICAL_ERRORS, SYMOPT_NO_PROMPTS, SYMOPT_UNDNAME,
        };
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        use windows::Win32::System::Threading::GetCurrentProcess;
        use windows::core::{PCWSTR, s, w};

        unsafe {
            let process = GetCurrentProcess();
            let previous_options = SymGetOptions();
            let _ = SymSetOptions(SYMOPT_DEFERRED_LOADS | SYMOPT_FAIL_CRITICAL_ERRORS
                | SYMOPT_NO_PROMPTS | SYMOPT_UNDNAME);
            // Explicit local-only search path, no download or debugger attach.
            let exe = std::env::current_exe().unwrap();
            let directory = exe.parent().unwrap().as_os_str();
            use std::os::windows::ffi::OsStrExt;
            let path: Vec<u16> = directory.encode_wide().chain([0]).collect();
            let initialized = SymInitializeW(process, PCWSTR(path.as_ptr()), true);
            if let Err(error) = initialized {
                let _ = SymSetOptions(previous_options);
                panic!("DbgHelp initialization in own test process failed: {error}");
            }
            // These existing system exports are resolved, never executed.
            let result = (|| {
                let module = GetModuleHandleW(w!("ucrtbase.dll")).ok()?;
                let address = GetProcAddress(module, s!("abort"))? as usize;
                symbol_name_from_address(process, address)
            })();
            let _ = SymCleanup(process);
            let _ = SymSetOptions(previous_options);
            assert_eq!(result.as_deref(), Some("abort+0x0"));
        }
    }
}
