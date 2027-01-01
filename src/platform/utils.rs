// src/utils.rs
use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Environment::SetCurrentDirectoryW;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;

static LOADER_MODULE: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct VsFixedFileInfo {
    signature: u32,
    struct_version: u32,
    file_version_ms: u32,
    file_version_ls: u32,
    product_version_ms: u32,
    product_version_ls: u32,
    file_flags_mask: u32,
    file_flags: u32,
    file_os: u32,
    file_type: u32,
    file_subtype: u32,
    file_date_ms: u32,
    file_date_ls: u32,
}

#[link(name = "version")]
unsafe extern "system" {
    fn GetFileVersionInfoSizeW(filename: *const u16, handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        filename: *const u16,
        handle: u32,
        len: u32,
        data: *mut c_void,
    ) -> i32;
    fn VerQueryValueW(
        block: *const c_void,
        sub_block: *const u16,
        value: *mut *mut c_void,
        len: *mut u32,
    ) -> i32;
}

pub fn set_loader_module_handle(module: usize) {
    LOADER_MODULE.store(module, Ordering::Release);
}

pub fn loader_module_handle() -> usize {
    LOADER_MODULE.load(Ordering::Acquire)
}

struct ProcessPaths {
    exe: PathBuf,
    directory: PathBuf,
}

// Windows' process executable module is stable for the lifetime of the
// process. Cache only a successful query; arbitrary DLL handles remain
// uncached because they can be unloaded/reused. Initialize the value before
// publishing to avoid owning an initialization lock during the Win32 call.
static PROCESS_PATHS: OnceLock<ProcessPaths> = OnceLock::new();

fn process_paths() -> Option<&'static ProcessPaths> {
    if let Some(paths) = PROCESS_PATHS.get() {
        return Some(paths);
    }
    let exe = query_module_path(0);
    if exe.as_os_str().is_empty() {
        return None;
    }
    let directory = exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let _ = PROCESS_PATHS.set(ProcessPaths { exe, directory });
    PROCESS_PATHS.get()
}

pub fn get_exe_path() -> PathBuf {
    process_paths().map(|paths| paths.exe.clone()).unwrap_or_default()
}

pub fn get_exe_directory() -> PathBuf {
    process_paths().map(|paths| paths.directory.clone()).unwrap_or_else(|| PathBuf::from("."))
}

pub fn get_loader_directory() -> PathBuf {
    let handle = loader_module_handle();
    if handle != 0 {
        let dir = get_module_directory(handle);
        if dir.exists() {
            return dir;
        }
    }
    get_exe_directory()
}

pub fn get_module_path(module: usize) -> PathBuf {
    if module == 0 {
        return get_exe_path();
    }
    query_module_path(module)
}

fn query_module_path(module: usize) -> PathBuf {
    let handle = (module != 0).then_some(HMODULE(module as *mut _));
    let mut short = [0u16; 260];
    let len = unsafe { GetModuleFileNameW(handle, &mut short) } as usize;
    if len < short.len() {
        return PathBuf::from(String::from_utf16_lossy(&short[..len]));
    }
    // Only long paths need heap storage. A return equal to nSize is
    // truncation, not a path that may be used for verification.
    let mut long = vec![0u16; 32_768];
    let len = unsafe { GetModuleFileNameW(handle, &mut long) } as usize;
    if len >= long.len() {
        return PathBuf::new();
    }
    PathBuf::from(String::from_utf16_lossy(&long[..len]))
}

pub fn get_module_directory(module: usize) -> PathBuf {
    if module == 0 {
        return get_exe_directory();
    }
    get_module_path(module)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Reads the Win32 fixed file version embedded in an executable or DLL.
pub fn read_file_version(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut ignored = 0u32;
        let size = GetFileVersionInfoSizeW(wide.as_ptr(), &mut ignored);
        if size == 0 {
            return None;
        }

        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(wide.as_ptr(), 0, size, data.as_mut_ptr() as *mut c_void) == 0 {
            return None;
        }

        let root_query = [b'\\' as u16, 0];
        let mut value: *mut c_void = std::ptr::null_mut();
        let mut value_len = 0u32;
        if VerQueryValueW(
            data.as_ptr() as *const c_void,
            root_query.as_ptr(),
            &mut value,
            &mut value_len,
        ) == 0
            || value.is_null()
            || value_len < std::mem::size_of::<VsFixedFileInfo>() as u32
        {
            return None;
        }

        let info = &*(value as *const VsFixedFileInfo);
        if info.signature != 0xFEEF04BD {
            return None;
        }

        Some(format!(
            "{}.{}.{}.{}",
            info.file_version_ms >> 16,
            info.file_version_ms & 0xFFFF,
            info.file_version_ls >> 16,
            info.file_version_ls & 0xFFFF
        ))
    }
}

pub fn current_application_version() -> Option<String> {
    read_file_version(&get_exe_path())
}

/// Call only at the start of a background worker. Windows applies the lower
/// scheduling and I/O priority to this thread, not to the game or the process.
pub fn lower_current_worker_priority() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

/// Diagnose the loader's reported failure without guessing which dependency
/// failed or searching/loading any additional libraries.
pub fn library_load_error(api: &str, error: &windows::core::Error, entry: &Path) -> String {
    let hr = error.code().0 as u32;
    let hint = match hr {
        0x8007_007E | 0x8007_0485 if !entry.is_file() => {
            " entry DLL no longer exists or cannot be reached; restore it from the original package."
        }
        0x8007_007E | 0x8007_0485 => {
            " entry DLL exists. An indirect dependency may be absent; Windows did not name it. Check the Mod's original dependencies and installation layout."
        }
        0x8007_00C1 | 0x8007_00D8 => match pe_machine(entry) {
            Some(machine) if (cfg!(target_arch = "x86_64") && machine != 0x8664) || (cfg!(target_arch = "aarch64") && machine != 0xAA64) => {
                return format!(
                    "{api} failed code=0x{hr:08X} message={} hint=Entry DLL machine 0x{machine:04X} does not match {}. Use the matching build from the original package.",
                    error.message(), std::env::consts::ARCH
                );
            }
            _ => {
                " Invalid or incompatible binary image; verify the DLL and its dependencies match the host architecture and package."
            }
        },
        0x8007_007F => {
            " An import could not be resolved; check that the Mod and its native dependencies are compatible versions."
        }
        0x8007_045A => {
            " The DLL or one of its dependencies failed initialization. Check the Mod's preceding diagnostics."
        }
        0x8007_36B1 => {
            " Windows could not create the side-by-side activation context. Check the vendor's runtime prerequisites."
        }
        0x8007_0005 => {
            " Windows denied access. Check that the original file is readable and allowed by system policy."
        }
        _ => "",
    };
    format!(
        "{api} failed code=0x{hr:08X} message={}{}",
        error.message(),
        if hint.is_empty() {
            String::new()
        } else {
            format!(" hint={}", hint.trim_start())
        }
    )
}

pub(crate) fn pe_machine(path: &Path) -> Option<u16> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos).ok()?;
    if dos[..2] != *b"MZ" {
        return None;
    }
    let offset = u32::from_le_bytes(dos[60..64].try_into().ok()?) as u64;
    if !(64..=1_048_576).contains(&offset) {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut header = [0; 6];
    file.read_exact(&mut header).ok()?;
    (header[..4] == *b"PE\0\0").then(|| u16::from_le_bytes([header[4], header[5]]))
}

/// 将当前工作目录设置为 EXE 所在目录。
pub fn set_exe_cwd() -> bool {
    let dir = get_exe_directory();
    let wide_path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { SetCurrentDirectoryW(PCWSTR(wide_path.as_ptr())).as_bool() }
}

#[cfg(test)]
mod process_path_tests {
    use super::*;

    #[test]
    fn cached_executable_paths_match_native_query() {
        let native = query_module_path(0);
        assert!(!native.as_os_str().is_empty());
        let directory = native.parent().unwrap();
        assert_eq!(get_exe_path(), native);
        assert_eq!(get_module_path(0), native);
        assert_eq!(get_exe_directory(), directory);
        assert_eq!(get_module_directory(0), directory);
    }
}
