// SPDX-License-Identifier: GPL-3.0-or-later
//
// ABI definitions for the XGameSave COM implementation exposed through
// xgameruntime!QueryApiImpl. Layouts mirror the public GDK XGameSave.h surface
// and the real 61-entry IXGameSaveImpl3 vtable (3 IUnknown + 27 IXGameSaveImpl
// + 3 IXGameSaveImpl2 + 28 IXGameSaveImpl3 extension entries).

use core::ffi::{c_char, c_void};

pub use crate::bootstrap::xuser_bridge::abi::{
    Guid, HResult, IID_IUNKNOWN, XAsyncBlock, XAsyncOp, XAsyncProviderData,
};

pub const S_OK: HResult = 0;
pub const E_FAIL: HResult = 0x8000_4005_u32 as i32;
pub const E_INVALIDARG: HResult = 0x8007_0057_u32 as i32;
pub const E_NOT_SUFFICIENT_BUFFER: HResult = 0x8007_007a_u32 as i32;
pub const E_NOTIMPL: HResult = 0x8000_4001_u32 as i32;
pub const E_POINTER: HResult = 0x8000_4003_u32 as i32;
pub const E_NOINTERFACE: HResult = 0x8000_4002_u32 as i32;

/// E_GS_INVALID_CONTAINER_NAME (documented in XGameSaveCreateContainer).
pub const E_GS_INVALID_CONTAINER_NAME: HResult = 0x8083_0001_u32 as i32;
/// HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND).
pub const HRESULT_FILE_NOT_FOUND: HResult = 0x8007_0002_u32 as i32;
/// HRESULT_FROM_WIN32(ERROR_DISK_FULL).
pub const HRESULT_DISK_FULL: HResult = 0x8007_0070_u32 as i32;

pub const CLSID_XGAMESAVE_IMPL: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
pub const IID_IXGAMESAVE_IMPL: Guid = CLSID_XGAMESAVE_IMPL;
pub const IID_IXGAMESAVE_IMPL2: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6e, 0xe2],
);
pub const IID_IXGAMESAVE_IMPL3: Guid = Guid::new(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);
pub const IID_IXGAMESAVE_2: Guid = Guid::new(
    0xab4a_e4fb,
    0x6508,
    0x4950,
    [0xa0, 0x32, 0x45, 0xfd, 0x4b, 0xf8, 0xc4, 0x3b],
);

pub type ContainerInfoCallback =
    unsafe extern "system" fn(*const XGameSaveContainerInfo, *mut c_void) -> u8;
pub type BlobInfoCallback =
    unsafe extern "system" fn(*const XGameSaveBlobInfo, *mut c_void) -> u8;

#[repr(C)]
pub struct XGameSaveBlobInfo {
    pub name: *const c_char,
    pub size: u32,
}

#[repr(C)]
pub struct XGameSaveBlob {
    pub info: XGameSaveBlobInfo,
    pub data: *mut u8,
}

#[repr(C)]
pub struct XGameSaveContainerInfo {
    pub name: *const c_char,
    pub display_name: *const c_char,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified_time: u64,
    pub needs_sync: u8,
}

#[repr(C)]
pub struct XGameSaveVtable {
    pub slots: [usize; 61],
}

#[repr(C)]
pub struct XGameSaveObject {
    pub vtable: *const XGameSaveVtable,
}

// The object is immutable and only exposes a static vtable pointer.
unsafe impl Send for XGameSaveObject {}
unsafe impl Sync for XGameSaveObject {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xgamesave_abi_layout_is_stable() {
        assert_eq!(core::mem::size_of::<XGameSaveBlobInfo>(), 16);
        assert_eq!(core::mem::size_of::<XGameSaveBlob>(), 24);
        assert_eq!(core::mem::size_of::<XGameSaveContainerInfo>(), 48);
        assert_eq!(core::mem::size_of::<XGameSaveVtable>(), 61 * 8);
    }
}
