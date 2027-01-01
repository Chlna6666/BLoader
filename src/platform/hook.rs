//! Architecture-specific native hook backend. Preserve the create/enable
//! lifecycle and report upstream failures instead of pretending a hook exists.

#[cfg(target_arch = "x86_64")]
pub(crate) use minhook::MinHook as Hook;

#[cfg(target_arch = "aarch64")]
mod arm64 {
    use minhook_detours_sys as ffi;
    use std::{ffi::c_void, ptr, sync::OnceLock};

    static INITIALIZED: OnceLock<Result<(), ffi::MH_STATUS>> = OnceLock::new();

    fn status(code: ffi::MH_STATUS) -> Result<(), ffi::MH_STATUS> {
        if code == ffi::MH_OK { Ok(()) } else { Err(code) }
    }

    fn initialize() -> Result<(), ffi::MH_STATUS> {
        *INITIALIZED.get_or_init(|| {
            let code = unsafe { ffi::MH_Initialize() };
            if code == ffi::MH_ERROR_ALREADY_INITIALIZED { Ok(()) } else { status(code) }
        })
    }

    pub(crate) struct Hook;

    impl Hook {
        pub(crate) unsafe fn create_hook(
            target: *mut c_void,
            detour: *mut c_void,
        ) -> Result<*mut c_void, ffi::MH_STATUS> {
            initialize()?;
            let mut original = ptr::null_mut();
            status(unsafe { ffi::MH_CreateHook(target, detour, &mut original) })?;
            if original.is_null() {
                let _ = unsafe { ffi::MH_RemoveHook(target) };
                return Err(ffi::MH_ERROR_UNSUPPORTED_FUNCTION);
            }
            Ok(original)
        }

        pub(crate) unsafe fn enable_hook(target: *mut c_void) -> Result<(), ffi::MH_STATUS> {
            initialize()?;
            status(unsafe { ffi::MH_EnableHook(target) })
        }

        pub(crate) unsafe fn enable_all_hooks() -> Result<(), ffi::MH_STATUS> {
            unsafe { Self::enable_hook(ptr::null_mut()) }
        }

        pub(crate) unsafe fn remove_hook(target: *mut c_void) -> Result<(), ffi::MH_STATUS> {
            initialize()?;
            status(unsafe { ffi::MH_RemoveHook(target) })
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub(crate) use arm64::Hook;
