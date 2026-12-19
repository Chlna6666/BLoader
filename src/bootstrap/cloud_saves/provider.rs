// SPDX-License-Identifier: GPL-3.0-or-later
//
// Custom IXGameSaveImpl3 COM object. Provider, container and update handles are
// process-local opaque pointers; all persistent state lives in the configured
// folder-backed Store. Async entry points use the official XThreading engine
// exposed by xgameruntime's QueryApiImpl so callbacks run through the game's
// normal task queue.

use core::ffi::{c_char, c_void, CStr};
use std::{
    collections::HashSet,
    mem,
    ptr,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use super::{
    abi::{
        BlobInfoCallback, ContainerInfoCallback, E_FAIL, E_INVALIDARG, E_NOTIMPL,
        E_NOT_SUFFICIENT_BUFFER, E_NOINTERFACE, E_POINTER, Guid, HResult,
        HRESULT_FILE_NOT_FOUND, IID_IUNKNOWN, IID_IXGAMESAVE_2, IID_IXGAMESAVE_IMPL,
        IID_IXGAMESAVE_IMPL2, IID_IXGAMESAVE_IMPL3, S_OK, XAsyncBlock, XAsyncOp,
        XAsyncProviderData,
        XGameSaveBlob, XGameSaveBlobInfo, XGameSaveContainerInfo, XGameSaveObject,
        XGameSaveVtable,
    },
    store::{ContainerInfo, Store, UpdateOp},
};
use crate::bootstrap::xuser_bridge::xasync;

static PROVIDERS: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
static CONTAINERS: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
static UPDATES: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
static OBJECT_VTABLE: OnceLock<XGameSaveVtable> = OnceLock::new();
static OBJECT: OnceLock<XGameSaveObject> = OnceLock::new();

#[derive(Clone)]
struct ProviderHandle {
    store: Arc<Store>,
    #[allow(dead_code)]
    config_id: String,
}

#[derive(Clone)]
struct ContainerHandle {
    store: Arc<Store>,
    name: String,
}

struct UpdateData {
    store: Arc<Store>,
    container_name: String,
    display_name: String,
    ops: Vec<UpdateOp>,
}

#[derive(Clone)]
struct UpdateHandle {
    inner: Arc<Mutex<UpdateData>>,
}

fn registry(cell: &'static OnceLock<Mutex<HashSet<usize>>>) -> MutexGuard<'static, HashSet<usize>> {
    cell.get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn register_handle<T>(cell: &'static OnceLock<Mutex<HashSet<usize>>>, value: T) -> *mut c_void {
    let raw = Box::into_raw(Box::new(value)).cast::<c_void>();
    registry(cell).insert(raw as usize);
    raw
}

fn unregister_handle<T>(cell: &'static OnceLock<Mutex<HashSet<usize>>>, raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let removed = registry(cell).remove(&(raw as usize));
    if removed {
        unsafe {
            drop(Box::from_raw(raw.cast::<T>()));
        }
    }
}

fn lookup_provider(raw: *mut c_void) -> Option<ProviderHandle> {
    if raw.is_null() {
        return None;
    }
    let guard = registry(&PROVIDERS);
    guard
        .contains(&(raw as usize))
        .then(|| unsafe { (&*raw.cast::<ProviderHandle>()).clone() })
}

fn lookup_container(raw: *mut c_void) -> Option<ContainerHandle> {
    if raw.is_null() {
        return None;
    }
    let guard = registry(&CONTAINERS);
    guard
        .contains(&(raw as usize))
        .then(|| unsafe { (&*raw.cast::<ContainerHandle>()).clone() })
}

fn lookup_update(raw: *mut c_void) -> Option<UpdateHandle> {
    if raw.is_null() {
        return None;
    }
    let guard = registry(&UPDATES);
    guard
        .contains(&(raw as usize))
        .then(|| unsafe { (&*raw.cast::<UpdateHandle>()).clone() })
}

fn cstr_to_string(ptr: *const c_char) -> Result<String, HResult> {
    if ptr.is_null() {
        return Err(E_INVALIDARG);
    }
    let value = unsafe { CStr::from_ptr(ptr) };
    value
        .to_str()
        .map(ToOwned::to_owned)
        .map_err(|_| E_INVALIDARG)
}

fn optional_cstr(ptr: *const c_char) -> Result<Option<String>, HResult> {
    if ptr.is_null() {
        Ok(None)
    } else {
        cstr_to_string(ptr).map(Some)
    }
}

fn identity_ptr(identity: &'static u8) -> *const c_void {
    (identity as *const u8).cast()
}

fn seconds_to_u64(value: u64) -> u64 {
    value
}

pub unsafe fn query_interface(iid: *const Guid, out: *mut *mut c_void) -> HResult {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    unsafe {
        out.write(ptr::null_mut());
    }
    let iid = unsafe { &*iid };
    let accepted = [
        IID_IUNKNOWN,
        IID_IXGAMESAVE_IMPL,
        IID_IXGAMESAVE_IMPL2,
        IID_IXGAMESAVE_IMPL3,
        IID_IXGAMESAVE_2,
    ]
    .contains(iid);
    if accepted {
        let object = OBJECT.get_or_init(|| XGameSaveObject {
            vtable: OBJECT_VTABLE.get_or_init(build_vtable),
        });
        unsafe {
            out.write((object as *const XGameSaveObject).cast_mut().cast());
        }
        return S_OK;
    }
    E_NOINTERFACE
}

unsafe extern "system" fn object_query_interface(
    _interface: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> HResult {
    unsafe { query_interface(iid, out) }
}

unsafe extern "system" fn add_ref(_interface: *mut c_void) -> u32 {
    2
}

unsafe extern "system" fn release(_interface: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn stub_notimpl() -> HResult {
    E_NOTIMPL
}

macro_rules! stub_slot {
    ($name:ident, $index:expr) => {
        unsafe extern "system" fn $name() -> HResult {
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                super::log(concat!("extension slot ", stringify!($index), " is not implemented"));
            }
            E_NOTIMPL
        }
    };
}

stub_slot!(stub_slot_33, 33);
stub_slot!(stub_slot_34, 34);
stub_slot!(stub_slot_35, 35);
stub_slot!(stub_slot_36, 36);
stub_slot!(stub_slot_37, 37);
stub_slot!(stub_slot_38, 38);
stub_slot!(stub_slot_39, 39);
stub_slot!(stub_slot_40, 40);
stub_slot!(stub_slot_41, 41);
stub_slot!(stub_slot_42, 42);
stub_slot!(stub_slot_43, 43);
stub_slot!(stub_slot_44, 44);
stub_slot!(stub_slot_45, 45);
stub_slot!(stub_slot_46, 46);
stub_slot!(stub_slot_47, 47);
stub_slot!(stub_slot_48, 48);
stub_slot!(stub_slot_49, 49);
stub_slot!(stub_slot_50, 50);
stub_slot!(stub_slot_51, 51);
stub_slot!(stub_slot_52, 52);
stub_slot!(stub_slot_53, 53);
stub_slot!(stub_slot_54, 54);
stub_slot!(stub_slot_55, 55);
stub_slot!(stub_slot_56, 56);
stub_slot!(stub_slot_57, 57);
stub_slot!(stub_slot_58, 58);
stub_slot!(stub_slot_59, 59);
stub_slot!(stub_slot_60, 60);

fn build_vtable() -> XGameSaveVtable {
    let mut slots = [stub_notimpl as usize; 61];
    let entries: [usize; 61] = [
        object_query_interface as usize,       // 0
        add_ref as usize,                      // 1
        release as usize,                      // 2
        initialize_provider as usize,          // 3
        initialize_provider_async as usize,    // 4
        initialize_provider_result as usize,   // 5
        close_provider as usize,               // 6
        get_remaining_quota as usize,          // 7
        get_remaining_quota_async as usize,    // 8
        get_remaining_quota_result as usize,   // 9
        delete_container as usize,             // 10
        delete_container_async as usize,       // 11
        delete_container_result as usize,      // 12
        get_container_info as usize,           // 13
        enumerate_container_info as usize,     // 14
        enumerate_container_info_by_name as usize, // 15
        create_container as usize,             // 16
        close_container as usize,              // 17
        enumerate_blob_info as usize,          // 18
        enumerate_blob_info_by_name as usize,  // 19
        read_blob_data as usize,               // 20
        read_blob_data_async as usize,         // 21
        read_blob_data_result as usize,        // 22
        create_update as usize,                // 23
        close_update as usize,                 // 24
        submit_blob_write as usize,            // 25
        submit_blob_delete as usize,           // 26
        submit_update as usize,                // 27
        submit_update_async as usize,          // 28
        submit_update_result as usize,         // 29
        files_get_folder_with_ui_async as usize, // 30
        files_get_folder_with_ui_result as usize, // 31
        files_get_remaining_quota as usize,    // 32
        stub_slot_33 as usize,
        stub_slot_34 as usize,
        stub_slot_35 as usize,
        stub_slot_36 as usize,
        stub_slot_37 as usize,
        stub_slot_38 as usize,
        stub_slot_39 as usize,
        stub_slot_40 as usize,
        stub_slot_41 as usize,
        stub_slot_42 as usize,
        stub_slot_43 as usize,
        stub_slot_44 as usize,
        stub_slot_45 as usize,
        stub_slot_46 as usize,
        stub_slot_47 as usize,
        stub_slot_48 as usize,
        stub_slot_49 as usize,
        stub_slot_50 as usize,
        stub_slot_51 as usize,
        stub_slot_52 as usize,
        stub_slot_53 as usize,
        stub_slot_54 as usize,
        stub_slot_55 as usize,
        stub_slot_56 as usize,
        stub_slot_57 as usize,
        stub_slot_58 as usize,
        stub_slot_59 as usize,
        stub_slot_60 as usize,
    ];
    slots.copy_from_slice(&entries);
    XGameSaveVtable { slots }
}

// ---------------------------------------------------------------------------
// Provider initialization
// ---------------------------------------------------------------------------

struct InitContext {
    config_id: String,
    user_key: String,
    provider: Option<*mut c_void>,
    claimed: bool,
}

unsafe extern "system" fn init_provider(
    operation: XAsyncOp,
    provider_data: *const XAsyncProviderData,
) -> HResult {
    if provider_data.is_null() {
        return E_POINTER;
    }
    let provider_data = unsafe { &*provider_data };
    let context = provider_data.context.cast::<InitContext>();
    if context.is_null() {
        return E_POINTER;
    }
    match operation {
        XAsyncOp::Begin => unsafe { xasync::schedule(provider_data.async_block, 0) },
        XAsyncOp::DoWork => {
            let context = unsafe { &mut *context };
            let (status, size) = match create_provider(&context.config_id, &context.user_key) {
                Ok(provider) => {
                    context.provider = Some(provider);
                    (S_OK, mem::size_of::<*mut c_void>())
                }
                Err(status) => (status, 0),
            };
            unsafe { xasync::complete(provider_data.async_block, status, size) };
            S_OK
        }
        XAsyncOp::GetResult => {
            let context = unsafe { &mut *context };
            let Some(provider) = context.provider else {
                return E_FAIL;
            };
            if provider_data.buffer.is_null() || provider_data.buffer_size < mem::size_of::<*mut c_void>()
            {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            unsafe {
                provider_data.buffer.cast::<*mut c_void>().write(provider);
            }
            context.claimed = true;
            S_OK
        }
        XAsyncOp::Cancel => S_OK,
        XAsyncOp::Cleanup => {
            let context = unsafe { Box::from_raw(context) };
            if !context.claimed
                && let Some(provider) = context.provider
            {
                unregister_handle::<ProviderHandle>(&PROVIDERS, provider);
            }
            S_OK
        }
    }
}

const NAME_INIT_PROVIDER: &[u8] = b"XGameSaveInitializeProviderAsync\0";
static ID_INIT_PROVIDER: u8 = 0x11;

fn resolve_user_key(requesting_user: *mut c_void) -> String {
    if let Some(xuid) = crate::bootstrap::xuser_bridge::user_xuid(requesting_user) {
        return xuid.to_string();
    }
    unsafe {
        let mut interface = ptr::null_mut();
        let status = crate::bootstrap::xuser_bridge::call_original_query(
            &crate::bootstrap::xuser_bridge::abi::CLSID_XUSER_IMPL,
            &crate::bootstrap::xuser_bridge::abi::IID_IXUSER_SIGN_OUT,
            &mut interface,
        );
        if status >= 0 && !interface.is_null() {
            let vtable = *(interface.cast::<*const usize>());
            let get_id: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u64) -> i32 =
                unsafe { mem::transmute(*vtable.add(11)) };
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                unsafe { mem::transmute(*vtable.add(2)) };
            let mut xuid = 0u64;
            let result = if requesting_user.is_null() {
                -1
            } else {
                get_id(interface, requesting_user, &mut xuid)
            };
            release(interface);
            if result == 0 && xuid != 0 {
                return xuid.to_string();
            }
        }
    }
    "default".to_string()
}

fn create_provider(config_id: &str, user_key: &str) -> Result<*mut c_void, HResult> {
    let store = super::store_for_config(config_id, user_key)
        .and_then(|store| {
            store.ensure_ready()?;
            Ok(store)
        })
        .map_err(|error| {
            crate::platform::error_dialog::cloud_storage_unavailable();
            error.hresult()
        })?;
    super::log(&format!(
        "InitializeProvider quota={} bytes",
        store.quota_bytes()
    ));
    Ok(register_handle(
        &PROVIDERS,
        ProviderHandle {
            store: Arc::new(store),
            config_id: config_id.to_string(),
        },
    ))
}

unsafe extern "system" fn initialize_provider(
    _interface: *mut c_void,
    requesting_user: *mut c_void,
    configuration_id: *const c_char,
    sync_on_demand: u8,
    provider: *mut *mut c_void,
) -> HResult {
    if provider.is_null() {
        return E_POINTER;
    }
    unsafe {
        provider.write(ptr::null_mut());
    }
    let config_id = match optional_cstr(configuration_id) {
        Ok(Some(value)) => value,
        Ok(None) => "default".to_string(),
        Err(status) => return status,
    };
    super::log(&format!("InitializeProvider sync_on_demand={sync_on_demand}"));
    match create_provider(&config_id, &resolve_user_key(requesting_user)) {
        Ok(raw) => {
            unsafe {
                provider.write(raw);
            }
            S_OK
        }
        Err(status) => status,
    }
}

unsafe extern "system" fn initialize_provider_async(
    _interface: *mut c_void,
    requesting_user: *mut c_void,
    configuration_id: *const c_char,
    sync_on_demand: u8,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let config_id = match optional_cstr(configuration_id) {
        Ok(Some(value)) => value,
        Ok(None) => "default".to_string(),
        Err(status) => return status,
    };
    super::log(&format!(
        "InitializeProviderAsync sync_on_demand={sync_on_demand}"
    ));
    // The caller owns the XUser handle. Only move the resolved identity to DoWork.
    let context = Box::into_raw(Box::new(InitContext {
        config_id,
        user_key: resolve_user_key(requesting_user),
        provider: None,
        claimed: false,
    }));
    let status = unsafe {
        xasync::begin(
            async_block,
            context.cast(),
            identity_ptr(&ID_INIT_PROVIDER),
            NAME_INIT_PROVIDER.as_ptr().cast(),
            init_provider,
        )
    };
    if status < 0 {
        unsafe {
            drop(Box::from_raw(context));
        }
    }
    status
}

unsafe extern "system" fn initialize_provider_result(
    _interface: *mut c_void,
    async_block: *mut XAsyncBlock,
    provider: *mut *mut c_void,
) -> HResult {
    if async_block.is_null() || provider.is_null() {
        return E_POINTER;
    }
    unsafe {
        xasync::get_result(
            async_block,
            identity_ptr(&ID_INIT_PROVIDER),
            mem::size_of::<*mut c_void>(),
            provider.cast(),
            ptr::null_mut(),
        )
    }
}

unsafe extern "system" fn close_provider(_interface: *mut c_void, provider: *mut c_void) {
    if !provider.is_null() {
        unregister_handle::<ProviderHandle>(&PROVIDERS, provider);
    }
}

// ---------------------------------------------------------------------------
// Quota
// ---------------------------------------------------------------------------

static ID_QUOTA_ASYNC: u8 = 0x12;
const NAME_QUOTA_ASYNC: &[u8] = b"XGameSaveGetRemainingQuotaAsync\0";

struct QuotaContext {
    value: i64,
}

unsafe extern "system" fn quota_provider(
    operation: XAsyncOp,
    provider_data: *const XAsyncProviderData,
) -> HResult {
    if provider_data.is_null() {
        return E_POINTER;
    }
    let provider_data = unsafe { &*provider_data };
    let context = provider_data.context.cast::<QuotaContext>();
    if context.is_null() {
        return E_POINTER;
    }
    match operation {
        XAsyncOp::Begin => unsafe { xasync::schedule(provider_data.async_block, 0) },
        XAsyncOp::DoWork => {
            unsafe {
                xasync::complete(
                    provider_data.async_block,
                    S_OK,
                    mem::size_of::<i64>(),
                );
            }
            S_OK
        }
        XAsyncOp::GetResult => {
            let context = unsafe { &*context };
            if provider_data.buffer.is_null()
                || provider_data.buffer_size < mem::size_of::<i64>()
            {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            unsafe {
                provider_data.buffer.cast::<i64>().write(context.value);
            }
            S_OK
        }
        XAsyncOp::Cancel => S_OK,
        XAsyncOp::Cleanup => {
            unsafe {
                drop(Box::from_raw(context));
            }
            S_OK
        }
    }
}

unsafe extern "system" fn get_remaining_quota_async(
    _interface: *mut c_void,
    provider: *mut c_void,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    let value = match provider.store.remaining_quota() {
        Ok(value) => value,
        Err(error) => return error.hresult(),
    };
    let context = Box::into_raw(Box::new(QuotaContext { value }));
    let status = unsafe {
        xasync::begin(
            async_block,
            context.cast(),
            identity_ptr(&ID_QUOTA_ASYNC),
            NAME_QUOTA_ASYNC.as_ptr().cast(),
            quota_provider,
        )
    };
    if status < 0 {
        unsafe {
            drop(Box::from_raw(context));
        }
    }
    status
}

unsafe extern "system" fn get_remaining_quota(
    _interface: *mut c_void,
    provider: *mut c_void,
    remaining_quota: *mut i64,
) -> HResult {
    if remaining_quota.is_null() {
        return E_POINTER;
    }
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    match provider.store.remaining_quota() {
        Ok(value) => {
            unsafe {
                remaining_quota.write(value);
            }
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

unsafe extern "system" fn get_remaining_quota_result(
    _interface: *mut c_void,
    async_block: *mut XAsyncBlock,
    remaining_quota: *mut i64,
) -> HResult {
    if async_block.is_null() || remaining_quota.is_null() {
        return E_POINTER;
    }
    unsafe {
        xasync::get_result(
            async_block,
            identity_ptr(&ID_QUOTA_ASYNC),
            mem::size_of::<i64>(),
            remaining_quota.cast(),
            ptr::null_mut(),
        )
    }
}

// ---------------------------------------------------------------------------
// Container enumeration and deletion
// ---------------------------------------------------------------------------

static ID_DELETE_ASYNC: u8 = 0x13;
const NAME_DELETE_ASYNC: &[u8] = b"XGameSaveDeleteContainerAsync\0";

struct DeleteContext {
    store: Arc<Store>,
    container: String,
    hr: HResult,
}

unsafe extern "system" fn delete_container_provider(
    operation: XAsyncOp,
    provider_data: *const XAsyncProviderData,
) -> HResult {
    if provider_data.is_null() {
        return E_POINTER;
    }
    let provider_data = unsafe { &*provider_data };
    let context = provider_data.context.cast::<DeleteContext>();
    if context.is_null() {
        return E_POINTER;
    }
    match operation {
        XAsyncOp::Begin => unsafe { xasync::schedule(provider_data.async_block, 0) },
        XAsyncOp::DoWork => {
            let context = unsafe { &mut *context };
            context.hr = match context.store.delete_container(&context.container) {
                Ok(()) => S_OK,
                Err(error) => error.hresult(),
            };
            unsafe {
                xasync::complete(
                    provider_data.async_block,
                    S_OK,
                    mem::size_of::<HResult>(),
                );
            }
            S_OK
        }
        XAsyncOp::GetResult => {
            let context = unsafe { &*context };
            if provider_data.buffer.is_null()
                || provider_data.buffer_size < mem::size_of::<HResult>()
            {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            unsafe {
                provider_data.buffer.cast::<HResult>().write(context.hr);
            }
            S_OK
        }
        XAsyncOp::Cancel => S_OK,
        XAsyncOp::Cleanup => {
            unsafe {
                drop(Box::from_raw(context));
            }
            S_OK
        }
    }
}

unsafe extern "system" fn delete_container(
    _interface: *mut c_void,
    provider: *mut c_void,
    container_name: *const c_char,
) -> HResult {
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    let container = match cstr_to_string(container_name) {
        Ok(value) => value,
        Err(status) => return status,
    };
    match provider.store.delete_container(&container) {
        Ok(()) => S_OK,
        Err(error) => error.hresult(),
    }
}

unsafe extern "system" fn delete_container_async(
    _interface: *mut c_void,
    provider: *mut c_void,
    container_name: *const c_char,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    let container = match cstr_to_string(container_name) {
        Ok(value) => value,
        Err(status) => return status,
    };
    let context = Box::into_raw(Box::new(DeleteContext {
        store: provider.store,
        container,
        hr: S_OK,
    }));
    let status = unsafe {
        xasync::begin(
            async_block,
            context.cast(),
            identity_ptr(&ID_DELETE_ASYNC),
            NAME_DELETE_ASYNC.as_ptr().cast(),
            delete_container_provider,
        )
    };
    if status < 0 {
        unsafe {
            drop(Box::from_raw(context));
        }
    }
    status
}

unsafe extern "system" fn delete_container_result(
    _interface: *mut c_void,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let mut status = E_FAIL;
    let result = unsafe {
        xasync::get_result(
            async_block,
            identity_ptr(&ID_DELETE_ASYNC),
            mem::size_of::<HResult>(),
            (&mut status as *mut HResult).cast(),
            ptr::null_mut(),
        )
    };
    if result < 0 { result } else { status }
}

fn emit_container_info(
    callback: ContainerInfoCallback,
    context: *mut c_void,
    info: &ContainerInfo,
) -> bool {
    let Ok(name) = std::ffi::CString::new(info.name.as_str()) else {
        return false;
    };
    let Ok(display_name) = std::ffi::CString::new(info.display_name.as_str()) else {
        return false;
    };
    let raw = XGameSaveContainerInfo {
        name: name.as_ptr(),
        display_name: display_name.as_ptr(),
        blob_count: info.blob_count(),
        total_size: info.total_size(),
        last_modified_time: seconds_to_u64(info.modified),
        needs_sync: u8::from(info.needs_sync),
    };
    unsafe { callback(&raw, context) != 0 }
}

unsafe extern "system" fn get_container_info(
    _interface: *mut c_void,
    provider: *mut c_void,
    container_name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerInfoCallback>,
) -> HResult {
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let container = match cstr_to_string(container_name) {
        Ok(value) => value,
        Err(status) => return status,
    };
    match provider.store.container_info(&container) {
        Ok(Some(info)) => {
            emit_container_info(callback, context, &info);
            S_OK
        }
        Ok(None) => HRESULT_FILE_NOT_FOUND,
        Err(error) => error.hresult(),
    }
}

unsafe fn enumerate_container_infos(
    provider: *mut c_void,
    prefix: Option<&str>,
    context: *mut c_void,
    callback: Option<ContainerInfoCallback>,
) -> HResult {
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let containers = match provider.store.enumerate_containers(prefix) {
        Ok(containers) => containers,
        Err(error) => return error.hresult(),
    };
    for info in &containers {
        if !emit_container_info(callback, context, info) {
            break;
        }
    }
    S_OK
}

unsafe extern "system" fn enumerate_container_info(
    _interface: *mut c_void,
    provider: *mut c_void,
    context: *mut c_void,
    callback: Option<ContainerInfoCallback>,
) -> HResult {
    unsafe { enumerate_container_infos(provider, None, context, callback) }
}

unsafe extern "system" fn enumerate_container_info_by_name(
    _interface: *mut c_void,
    provider: *mut c_void,
    container_name_prefix: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerInfoCallback>,
) -> HResult {
    let prefix = match optional_cstr(container_name_prefix) {
        Ok(prefix) => prefix,
        Err(status) => return status,
    };
    unsafe { enumerate_container_infos(provider, prefix.as_deref(), context, callback) }
}

// ---------------------------------------------------------------------------
// Containers and blob enumeration
// ---------------------------------------------------------------------------

unsafe extern "system" fn create_container(
    _interface: *mut c_void,
    provider: *mut c_void,
    container_name: *const c_char,
    container: *mut *mut c_void,
) -> HResult {
    if container.is_null() {
        return E_POINTER;
    }
    unsafe {
        container.write(ptr::null_mut());
    }
    let Some(provider) = lookup_provider(provider) else {
        return E_INVALIDARG;
    };
    let name = match cstr_to_string(container_name) {
        Ok(value) => value,
        Err(status) => return status,
    };
    if let Err(error) = super::store::validate_container_name(&name) {
        return error.hresult();
    }
    let raw = register_handle(
        &CONTAINERS,
        ContainerHandle {
            store: provider.store,
            name,
        },
    );
    unsafe {
        container.write(raw);
    }
    S_OK
}

unsafe extern "system" fn close_container(_interface: *mut c_void, container: *mut c_void) {
    if !container.is_null() {
        unregister_handle::<ContainerHandle>(&CONTAINERS, container);
    }
}

fn emit_blob_infos(callback: BlobInfoCallback, context: *mut c_void, blobs: &[(String, u64)]) {
    for (name, size) in blobs {
        let Ok(name) = std::ffi::CString::new(name.as_str()) else {
            break;
        };
        let info = XGameSaveBlobInfo {
            name: name.as_ptr(),
            size: (*size).min(u32::MAX as u64) as u32,
        };
        if unsafe { callback(&info, context) } == 0 {
            break;
        }
    }
}

unsafe fn enumerate_blobs_for(
    container: *mut c_void,
    prefix: Option<&str>,
    context: *mut c_void,
    callback: Option<BlobInfoCallback>,
) -> HResult {
    let Some(container) = lookup_container(container) else {
        return E_INVALIDARG;
    };
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let blobs = match container.store.enumerate_blobs(&container.name, prefix) {
        Ok(blobs) => blobs,
        Err(error) => return error.hresult(),
    };
    emit_blob_infos(callback, context, &blobs);
    S_OK
}

unsafe extern "system" fn enumerate_blob_info(
    _interface: *mut c_void,
    container: *mut c_void,
    context: *mut c_void,
    callback: Option<BlobInfoCallback>,
) -> HResult {
    unsafe { enumerate_blobs_for(container, None, context, callback) }
}

unsafe extern "system" fn enumerate_blob_info_by_name(
    _interface: *mut c_void,
    container: *mut c_void,
    blob_name_prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobInfoCallback>,
) -> HResult {
    let prefix = match optional_cstr(blob_name_prefix) {
        Ok(prefix) => prefix,
        Err(status) => return status,
    };
    unsafe { enumerate_blobs_for(container, prefix.as_deref(), context, callback) }
}

// ---------------------------------------------------------------------------
// Blob reading
// ---------------------------------------------------------------------------

fn packed_blob_size(blobs: &[(String, Vec<u8>)]) -> usize {
    if blobs.is_empty() {
        return 0;
    }
    let structs = blobs.len().saturating_mul(mem::size_of::<XGameSaveBlob>());
    let data = blobs.iter().map(|(_, data)| data.len()).sum::<usize>();
    let names = blobs.iter().map(|(name, _)| name.len() + 1).sum::<usize>();
    structs.saturating_add(data).saturating_add(names)
}

fn write_blob_result(
    buffer: *mut XGameSaveBlob,
    buffer_size: usize,
    blobs: &[(String, Vec<u8>)],
    fallback_names: Option<&[*const c_char]>,
) -> HResult {
    if blobs.is_empty() {
        return S_OK;
    }
    if buffer.is_null() {
        return E_POINTER;
    }
    let structs_size = match blobs.len().checked_mul(mem::size_of::<XGameSaveBlob>()) {
        Some(size) => size,
        None => return E_FAIL,
    };
    let data_size = match blobs
        .iter()
        .try_fold(0usize, |total, (_, data)| total.checked_add(data.len()))
    {
        Some(size) => size,
        None => return E_FAIL,
    };
    let names_size = match blobs
        .iter()
        .try_fold(0usize, |total, (name, _)| total.checked_add(name.len() + 1))
    {
        Some(size) => size,
        None => return E_FAIL,
    };
    let minimal_size = match structs_size.checked_add(data_size) {
        Some(size) => size,
        None => return E_FAIL,
    };
    let full_size = match minimal_size.checked_add(names_size) {
        Some(size) => size,
        None => return E_FAIL,
    };
    if buffer_size < minimal_size {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    let names_inline = buffer_size >= full_size;
    if !names_inline && fallback_names.is_none() {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    let base = buffer.cast::<u8>();
    let mut data_offset = structs_size;
    let mut names_offset = minimal_size;
    for (index, (name, data)) in blobs.iter().enumerate() {
        let data_ptr = unsafe { base.add(data_offset) };
        let name_ptr = if names_inline {
            let slot_ptr = unsafe { base.add(names_offset) };
            unsafe {
                ptr::copy_nonoverlapping(name.as_ptr(), slot_ptr, name.len());
                *slot_ptr.add(name.len()) = 0;
            }
            names_offset += name.len() + 1;
            slot_ptr.cast::<c_char>()
        } else {
            match fallback_names.and_then(|names| names.get(index)) {
                Some(ptr) => *ptr,
                None => return E_INVALIDARG,
            }
        };
        if data.len() > u32::MAX as usize {
            return E_FAIL;
        }
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), data_ptr, data.len());
            buffer.add(index).write(XGameSaveBlob {
                info: XGameSaveBlobInfo {
                    name: name_ptr,
                    size: data.len() as u32,
                },
                data: data_ptr,
            });
        }
        data_offset += data.len();
    }
    S_OK
}

unsafe extern "system" fn read_blob_data(
    _interface: *mut c_void,
    container: *mut c_void,
    blob_names: *const *const c_char,
    count_of_blobs: *mut u32,
    blobs_size: usize,
    blob_data: *mut XGameSaveBlob,
) -> HResult {
    if count_of_blobs.is_null() {
        return E_POINTER;
    }
    let requested = unsafe { *count_of_blobs } as usize;
    if requested == 0 {
        unsafe {
            count_of_blobs.write(0);
        }
        return S_OK;
    }
    if blob_names.is_null() || blob_data.is_null() {
        return E_POINTER;
    }
    let Some(container) = lookup_container(container) else {
        return E_INVALIDARG;
    };
    let mut names = Vec::with_capacity(requested);
    let mut name_ptrs = Vec::with_capacity(requested);
    for index in 0..requested {
        let ptr = unsafe { *blob_names.add(index) };
        if ptr.is_null() {
            return E_INVALIDARG;
        }
        let name = match cstr_to_string(ptr) {
            Ok(name) => name,
            Err(status) => return status,
        };
        names.push(name);
        name_ptrs.push(ptr);
    }
    let blobs = match container.store.read_blobs(&container.name, &names) {
        Ok(blobs) => blobs,
        Err(error) => return error.hresult(),
    };
    let status = write_blob_result(blob_data, blobs_size, &blobs, Some(&name_ptrs));
    if status >= 0 {
        unsafe {
            count_of_blobs.write(blobs.len() as u32);
        }
    }
    status
}

static ID_READ_ASYNC: u8 = 0x14;
const NAME_READ_ASYNC: &[u8] = b"XGameSaveReadBlobDataAsync\0";

struct ReadContext {
    store: Arc<Store>,
    container: String,
    names: Vec<String>,
    blobs: Option<Vec<(String, Vec<u8>)>>,
    hr: HResult,
}

unsafe extern "system" fn read_blob_data_provider(
    operation: XAsyncOp,
    provider_data: *const XAsyncProviderData,
) -> HResult {
    if provider_data.is_null() {
        return E_POINTER;
    }
    let provider_data = unsafe { &*provider_data };
    let context = provider_data.context.cast::<ReadContext>();
    if context.is_null() {
        return E_POINTER;
    }
    match operation {
        XAsyncOp::Begin => unsafe { xasync::schedule(provider_data.async_block, 0) },
        XAsyncOp::DoWork => {
            let context = unsafe { &mut *context };
            match context.store.read_blobs(&context.container, &context.names) {
                Ok(blobs) => {
                    let required = packed_blob_size(&blobs).saturating_add(mem::size_of::<u32>());
                    context.blobs = Some(blobs);
                    unsafe {
                        xasync::complete(provider_data.async_block, S_OK, required);
                    }
                }
                Err(error) => {
                    context.hr = error.hresult();
                    context.blobs = None;
                    unsafe {
                        xasync::complete(
                            provider_data.async_block,
                            S_OK,
                            mem::size_of::<HResult>(),
                        );
                    }
                }
            }
            S_OK
        }
        XAsyncOp::GetResult => {
            let context = unsafe { &*context };
            if context.hr < 0 {
                if provider_data.buffer.is_null()
                    || provider_data.buffer_size < mem::size_of::<HResult>()
                {
                    return E_NOT_SUFFICIENT_BUFFER;
                }
                unsafe {
                    provider_data.buffer.cast::<HResult>().write(context.hr);
                }
                return S_OK;
            }
            let Some(blobs) = context.blobs.as_ref() else {
                return E_FAIL;
            };
            let packed = packed_blob_size(blobs);
            let required = packed.saturating_add(mem::size_of::<u32>());
            if provider_data.buffer.is_null() || provider_data.buffer_size < required {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            let status = write_blob_result(
                provider_data.buffer.cast::<XGameSaveBlob>(),
                packed,
                blobs,
                None,
            );
            if status < 0 {
                return status;
            }
            unsafe {
                provider_data
                    .buffer
                    .cast::<u8>()
                    .add(packed)
                    .cast::<u32>()
                    .write(blobs.len() as u32);
            }
            S_OK
        }
        XAsyncOp::Cancel => S_OK,
        XAsyncOp::Cleanup => {
            unsafe {
                drop(Box::from_raw(context));
            }
            S_OK
        }
    }
}

unsafe extern "system" fn read_blob_data_async(
    _interface: *mut c_void,
    container: *mut c_void,
    blob_names: *const *const c_char,
    count_of_blobs: u32,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let Some(container) = lookup_container(container) else {
        return E_INVALIDARG;
    };
    let count = count_of_blobs as usize;
    if count > 100_000 {
        return E_INVALIDARG;
    }
    let mut names = Vec::with_capacity(count);
    if count > 0 && blob_names.is_null() {
        return E_POINTER;
    }
    for index in 0..count {
        let ptr = unsafe { *blob_names.add(index) };
        match cstr_to_string(ptr) {
            Ok(name) => names.push(name),
            Err(status) => return status,
        }
    }
    let context = Box::into_raw(Box::new(ReadContext {
        store: container.store,
        container: container.name,
        names,
        blobs: None,
        hr: S_OK,
    }));
    let status = unsafe {
        xasync::begin(
            async_block,
            context.cast(),
            identity_ptr(&ID_READ_ASYNC),
            NAME_READ_ASYNC.as_ptr().cast(),
            read_blob_data_provider,
        )
    };
    if status < 0 {
        unsafe {
            drop(Box::from_raw(context));
        }
    }
    status
}

unsafe extern "system" fn read_blob_data_result(
    _interface: *mut c_void,
    async_block: *mut XAsyncBlock,
    blobs_size: usize,
    blob_data: *mut XGameSaveBlob,
    count_of_blobs: *mut u32,
) -> HResult {
    if async_block.is_null() || count_of_blobs.is_null() {
        return E_POINTER;
    }
    let mut required = 0usize;
    let status = unsafe { xasync::get_result_size(async_block, &mut required) };
    if status < 0 {
        return status;
    }
    if required < mem::size_of::<i32>() {
        return E_FAIL;
    }
    if blob_data.is_null() || blobs_size < required {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    let status = unsafe {
        xasync::get_result(
            async_block,
            identity_ptr(&ID_READ_ASYNC),
            blobs_size,
            blob_data.cast(),
            ptr::null_mut(),
        )
    };
    if status < 0 {
        return status;
    }
    let marker = unsafe {
        blob_data
            .cast::<u8>()
            .add(required - mem::size_of::<i32>())
            .cast::<i32>()
            .read()
    };
    if marker < 0 {
        return marker;
    }
    unsafe {
        count_of_blobs.write(marker as u32);
    }
    S_OK
}

// ---------------------------------------------------------------------------
// Updates
// ---------------------------------------------------------------------------

unsafe extern "system" fn create_update(
    _interface: *mut c_void,
    container: *mut c_void,
    container_display_name: *const c_char,
    update: *mut *mut c_void,
) -> HResult {
    if update.is_null() {
        return E_POINTER;
    }
    unsafe {
        update.write(ptr::null_mut());
    }
    let Some(container) = lookup_container(container) else {
        return E_INVALIDARG;
    };
    let display_name = match optional_cstr(container_display_name) {
        Ok(Some(value)) => value,
        Ok(None) => container.name.clone(),
        Err(status) => return status,
    };
    if display_name.len() > 256 {
        return E_INVALIDARG;
    }
    let raw = register_handle(
        &UPDATES,
        UpdateHandle {
            inner: Arc::new(Mutex::new(UpdateData {
                store: container.store,
                container_name: container.name,
                display_name,
                ops: Vec::new(),
            })),
        },
    );
    unsafe {
        update.write(raw);
    }
    S_OK
}

unsafe extern "system" fn close_update(_interface: *mut c_void, update: *mut c_void) {
    if !update.is_null() {
        unregister_handle::<UpdateHandle>(&UPDATES, update);
    }
}

unsafe extern "system" fn submit_blob_write(
    _interface: *mut c_void,
    update: *mut c_void,
    blob_name: *const c_char,
    data: *mut u8,
    byte_count: usize,
) -> HResult {
    let Some(update) = lookup_update(update) else {
        return E_INVALIDARG;
    };
    let name = match cstr_to_string(blob_name) {
        Ok(name) => name,
        Err(status) => return status,
    };
    if let Err(error) = super::store::validate_blob_name(&name) {
        return error.hresult();
    }
    if byte_count > 512 * 1024 * 1024 {
        return E_INVALIDARG;
    }
    if byte_count > 0 && data.is_null() {
        return E_POINTER;
    }
    let mut data_guard = update
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let duplicate = data_guard
        .ops
        .iter()
        .any(|op| op.name() == name);
    if duplicate {
        return E_INVALIDARG;
    }
    let bytes = if byte_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, byte_count) }.to_vec()
    };
    let current = data_guard
        .ops
        .iter()
        .map(|op| match op {
            UpdateOp::Write { data, .. } => data.len(),
            UpdateOp::Delete { .. } => 0,
        })
        .sum::<usize>();
    if current.saturating_add(bytes.len()) > 512 * 1024 * 1024 {
        return E_INVALIDARG;
    }
    data_guard.ops.push(UpdateOp::Write { name, data: bytes });
    S_OK
}

unsafe extern "system" fn submit_blob_delete(
    _interface: *mut c_void,
    update: *mut c_void,
    blob_name: *const c_char,
) -> HResult {
    let Some(update) = lookup_update(update) else {
        return E_INVALIDARG;
    };
    let name = match cstr_to_string(blob_name) {
        Ok(name) => name,
        Err(status) => return status,
    };
    if let Err(error) = super::store::validate_blob_name(&name) {
        return error.hresult();
    }
    let mut data_guard = update
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if data_guard.ops.iter().any(|op| op.name() == name) {
        return E_INVALIDARG;
    }
    data_guard.ops.push(UpdateOp::Delete { name });
    S_OK
}

fn submit_update_data(data: &mut UpdateData) -> HResult {
    let status = match data.store.apply_update(
        &data.container_name,
        Some(&data.display_name),
        &data.ops,
    ) {
        Ok(()) => S_OK,
        Err(error) => error.hresult(),
    };
    if status >= 0 {
        data.ops.clear();
    }
    status
}

unsafe extern "system" fn submit_update(_interface: *mut c_void, update: *mut c_void) -> HResult {
    let Some(update) = lookup_update(update) else {
        return E_INVALIDARG;
    };
    let mut data = update
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    submit_update_data(&mut data)
}

static ID_UPDATE_ASYNC: u8 = 0x15;
const NAME_UPDATE_ASYNC: &[u8] = b"XGameSaveSubmitUpdateAsync\0";

struct UpdateContext {
    inner: Arc<Mutex<UpdateData>>,
    hr: HResult,
}

unsafe extern "system" fn update_provider(
    operation: XAsyncOp,
    provider_data: *const XAsyncProviderData,
) -> HResult {
    if provider_data.is_null() {
        return E_POINTER;
    }
    let provider_data = unsafe { &*provider_data };
    let context = provider_data.context.cast::<UpdateContext>();
    if context.is_null() {
        return E_POINTER;
    }
    match operation {
        XAsyncOp::Begin => unsafe { xasync::schedule(provider_data.async_block, 0) },
        XAsyncOp::DoWork => {
            let context = unsafe { &mut *context };
            let status = {
                let mut data = context
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                submit_update_data(&mut data)
            };
            context.hr = status;
            unsafe {
                xasync::complete(
                    provider_data.async_block,
                    S_OK,
                    mem::size_of::<HResult>(),
                );
            }
            S_OK
        }
        XAsyncOp::GetResult => {
            let context = unsafe { &*context };
            if provider_data.buffer.is_null()
                || provider_data.buffer_size < mem::size_of::<HResult>()
            {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            unsafe {
                provider_data.buffer.cast::<HResult>().write(context.hr);
            }
            S_OK
        }
        XAsyncOp::Cancel => S_OK,
        XAsyncOp::Cleanup => {
            unsafe {
                drop(Box::from_raw(context));
            }
            S_OK
        }
    }
}

unsafe extern "system" fn submit_update_async(
    _interface: *mut c_void,
    update: *mut c_void,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let Some(update) = lookup_update(update) else {
        return E_INVALIDARG;
    };
    let context = Box::into_raw(Box::new(UpdateContext {
        inner: update.inner,
        hr: S_OK,
    }));
    let status = unsafe {
        xasync::begin(
            async_block,
            context.cast(),
            identity_ptr(&ID_UPDATE_ASYNC),
            NAME_UPDATE_ASYNC.as_ptr().cast(),
            update_provider,
        )
    };
    if status < 0 {
        unsafe {
            drop(Box::from_raw(context));
        }
    }
    status
}

unsafe extern "system" fn submit_update_result(
    _interface: *mut c_void,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let mut status = E_FAIL;
    let result = unsafe {
        xasync::get_result(
            async_block,
            identity_ptr(&ID_UPDATE_ASYNC),
            mem::size_of::<HResult>(),
            (&mut status as *mut HResult).cast(),
            ptr::null_mut(),
        )
    };
    if result < 0 { result } else { status }
}

// ---------------------------------------------------------------------------
// XGameSaveFiles folder mapping
// ---------------------------------------------------------------------------

static ID_FILES_FOLDER_ASYNC: u8 = 0x16;
const NAME_FILES_FOLDER_ASYNC: &[u8] = b"XGameSaveFilesGetFolderWithUiAsync\0";

struct FolderContext {
    path: std::path::PathBuf,
    folder: Vec<u8>,
    hr: HResult,
}

unsafe extern "system" fn folder_provider(
    operation: XAsyncOp,
    provider_data: *const XAsyncProviderData,
) -> HResult {
    if provider_data.is_null() {
        return E_POINTER;
    }
    let provider_data = unsafe { &*provider_data };
    let context = provider_data.context.cast::<FolderContext>();
    if context.is_null() {
        return E_POINTER;
    }
    match operation {
        XAsyncOp::Begin => unsafe { xasync::schedule(provider_data.async_block, 0) },
        XAsyncOp::DoWork => {
            let context = unsafe { &mut *context };
            if std::fs::create_dir_all(&context.path).is_err() {
                context.hr = E_FAIL;
                crate::platform::error_dialog::cloud_storage_unavailable();
            }
            let required = if context.hr == S_OK { context.folder.len() } else { 0 };
            unsafe {
                xasync::complete(provider_data.async_block, context.hr, required);
            }
            S_OK
        }
        XAsyncOp::GetResult => {
            let context = unsafe { &*context };
            if context.hr < 0 {
                return context.hr;
            }
            if context.folder.is_empty() {
                return S_OK;
            }
            if provider_data.buffer.is_null() || provider_data.buffer_size < context.folder.len() {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            unsafe {
                ptr::copy_nonoverlapping(
                    context.folder.as_ptr(),
                    provider_data.buffer.cast::<u8>(),
                    context.folder.len(),
                );
            }
            S_OK
        }
        XAsyncOp::Cancel => S_OK,
        XAsyncOp::Cleanup => {
            unsafe {
                drop(Box::from_raw(context));
            }
            S_OK
        }
    }
}

unsafe extern "system" fn files_get_folder_with_ui_async(
    _interface: *mut c_void,
    requesting_user: *mut c_void,
    configuration_id: *const c_char,
    async_block: *mut XAsyncBlock,
) -> HResult {
    if async_block.is_null() {
        return E_POINTER;
    }
    let config_id = match optional_cstr(configuration_id) {
        Ok(Some(value)) => value,
        Ok(None) => "default".to_string(),
        Err(status) => return status,
    };
    let folder = match super::files_folder_for_config(&config_id, &resolve_user_key(requesting_user)) {
        Ok(path) => path,
        Err(error) => return error.hresult(),
    };
    let mut bytes = folder.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    let context = Box::into_raw(Box::new(FolderContext {
        path: folder,
        folder: bytes,
        hr: S_OK,
    }));
    let status = unsafe {
        xasync::begin(
            async_block,
            context.cast(),
            identity_ptr(&ID_FILES_FOLDER_ASYNC),
            NAME_FILES_FOLDER_ASYNC.as_ptr().cast(),
            folder_provider,
        )
    };
    if status < 0 {
        unsafe {
            drop(Box::from_raw(context));
        }
    }
    status
}

unsafe extern "system" fn files_get_folder_with_ui_result(
    _interface: *mut c_void,
    async_block: *mut XAsyncBlock,
    folder_size: usize,
    folder_result: *mut c_char,
) -> HResult {
    if async_block.is_null() || folder_result.is_null() {
        return E_POINTER;
    }
    unsafe {
        xasync::get_result(
            async_block,
            identity_ptr(&ID_FILES_FOLDER_ASYNC),
            folder_size,
            folder_result.cast(),
            ptr::null_mut(),
        )
    }
}

unsafe extern "system" fn files_get_remaining_quota(
    _interface: *mut c_void,
    user: *mut c_void,
    configuration_id: *const c_char,
    remaining_quota: *mut i64,
) -> HResult {
    if remaining_quota.is_null() {
        return E_POINTER;
    }
    let config_id = match optional_cstr(configuration_id) {
        Ok(Some(value)) => value,
        Ok(None) => "default".to_string(),
        Err(status) => return status,
    };
    let store = match super::store_for_config(&config_id, &resolve_user_key(user)) {
        Ok(store) => store,
        Err(error) => return error.hresult(),
    };
    match store.remaining_quota() {
        Ok(value) => {
            unsafe {
                remaining_quota.write(value);
            }
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vtable_has_sixty_one_entries_with_expected_prefix() {
        let vtable = build_vtable();
        assert_eq!(vtable.slots.len(), 61);
        assert_eq!(vtable.slots[0], object_query_interface as usize);
        assert_eq!(vtable.slots[32], files_get_remaining_quota as usize);
        assert_eq!(vtable.slots[60], stub_slot_60 as usize);
    }

    #[test]
    fn blob_result_layout_packs_names_and_data() {
        let blobs = vec![
            ("level.dat".to_string(), vec![1u8, 2, 3]),
            ("db/000.log".to_string(), vec![4u8, 5]),
        ];
        let full = packed_blob_size(&blobs);
        assert_eq!(
            full,
            2 * mem::size_of::<XGameSaveBlob>()
                + 3
                + 2
                + "level.dat".len()
                + 1
                + "db/000.log".len()
                + 1
        );
        let mut buffer = vec![0u64; full.div_ceil(8)];
        let status = write_blob_result(
            buffer.as_mut_ptr().cast(),
            full,
            &blobs,
            None,
        );
        assert_eq!(status, S_OK);
        unsafe {
            let entries = buffer.as_ptr().cast::<XGameSaveBlob>();
            let first = &*entries;
            assert_eq!(first.info.size, 3);
            assert_eq!(
                CStr::from_ptr(first.info.name).to_str().unwrap(),
                "level.dat"
            );
            assert_eq!(std::slice::from_raw_parts(first.data, 3), &[1, 2, 3]);
            let second = &*entries.add(1);
            assert_eq!(second.info.size, 2);
            assert_eq!(
                CStr::from_ptr(second.info.name).to_str().unwrap(),
                "db/000.log"
            );
            assert_eq!(std::slice::from_raw_parts(second.data, 2), &[4, 5]);
        }
    }

    static TEST_CONFIG_LOCK: Mutex<()> = Mutex::new(());

    struct CallbackCapture {
        name: String,
        display_name: String,
        blob_count: u32,
        total_size: u64,
    }

    unsafe extern "system" fn capture_container(
        info: *const XGameSaveContainerInfo,
        context: *mut c_void,
    ) -> u8 {
        let capture = unsafe { &mut *context.cast::<CallbackCapture>() };
        let info = unsafe { &*info };
        capture.name = unsafe { CStr::from_ptr(info.name) }
            .to_string_lossy()
            .into_owned();
        capture.display_name = unsafe { CStr::from_ptr(info.display_name) }
            .to_string_lossy()
            .into_owned();
        capture.blob_count = info.blob_count;
        capture.total_size = info.total_size;
        0
    }

    #[test]
    fn synchronous_com_round_trip() {
        let _config_guard = TEST_CONFIG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "bloader-cloud-com-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let config = crate::config::Config {
            enable_custom_cloud_saves: true,
            custom_cloud_saves_isolate_users: false, // The COM fixture supplies a null XUser.
            custom_cloud_saves_root: root.to_string_lossy().into_owned(),
            custom_cloud_saves_quota_mb: 64,
            ..crate::config::Config::default()
        };
        super::super::update_config(&config);
        assert!(super::super::enabled());

        let config_id = std::ffi::CString::new("SCID-test").unwrap();
        let mut provider = ptr::null_mut();
        let status = unsafe {
            initialize_provider(
                ptr::null_mut(),
                ptr::null_mut(),
                config_id.as_ptr(),
                1,
                &mut provider,
            )
        };
        assert_eq!(status, S_OK);
        assert!(!provider.is_null());

        let container_name = std::ffi::CString::new("WORLDabc").unwrap();
        let mut container = ptr::null_mut();
        let status = unsafe {
            create_container(
                ptr::null_mut(),
                provider,
                container_name.as_ptr(),
                &mut container,
            )
        };
        assert_eq!(status, S_OK);
        assert!(!container.is_null());

        let display_name = std::ffi::CString::new("My World").unwrap();
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe {
                create_update(
                    ptr::null_mut(),
                    container,
                    display_name.as_ptr(),
                    &mut update,
                )
            },
            S_OK
        );
        let blob_name = b"level.dat ";
        let mut blob_data = vec![10u8, 20, 30];
        assert_eq!(
            unsafe {
                submit_blob_write(
                    ptr::null_mut(),
                    update,
                    blob_name.as_ptr().cast(),
                    blob_data.as_mut_ptr(),
                    blob_data.len(),
                )
            },
            S_OK
        );
        assert_eq!(
            unsafe { submit_update(ptr::null_mut(), update) },
            S_OK
        );
        unsafe {
            close_update(ptr::null_mut(), update);
            close_container(ptr::null_mut(), container);
        }

        let mut remaining = 0i64;
        assert_eq!(
            unsafe { get_remaining_quota(ptr::null_mut(), provider, &mut remaining) },
            S_OK
        );
        assert_eq!(remaining as u64, 64 * 1024 * 1024 - 3);

        let mut capture = CallbackCapture {
            name: String::new(),
            display_name: String::new(),
            blob_count: 0,
            total_size: 0,
        };
        assert_eq!(
            unsafe {
                get_container_info(
                    ptr::null_mut(),
                    provider,
                    container_name.as_ptr(),
                    (&mut capture as *mut CallbackCapture).cast(),
                    Some(capture_container),
                )
            },
            S_OK
        );
        assert_eq!(capture.name, "WORLDabc");
        assert_eq!(capture.display_name, "My World");
        assert_eq!(capture.blob_count, 1);
        assert_eq!(capture.total_size, 3);

        let mut reread = ptr::null_mut();
        assert_eq!(
            unsafe {
                create_container(
                    ptr::null_mut(),
                    provider,
                    container_name.as_ptr(),
                    &mut reread,
                )
            },
            S_OK
        );
        let name_ptrs = [blob_name.as_ptr().cast::<c_char>()];
        let mut count = 1u32;
        let mut buffer = vec![0u64; 4];
        let status = unsafe {
            read_blob_data(
                ptr::null_mut(),
                reread,
                name_ptrs.as_ptr(),
                &mut count,
                buffer.len() * 8,
                buffer.as_mut_ptr().cast(),
            )
        };
        assert_eq!(status, S_OK);
        assert_eq!(count, 1);
        unsafe {
            let entry = &*buffer.as_ptr().cast::<XGameSaveBlob>();
            assert_eq!(entry.info.size, 3);
            assert_eq!(entry.info.name, name_ptrs[0]);
            assert_eq!(std::slice::from_raw_parts(entry.data, 3), &[10, 20, 30]);
            close_container(ptr::null_mut(), reread);
        }

        assert_eq!(
            unsafe { delete_container(ptr::null_mut(), provider, container_name.as_ptr()) },
            S_OK
        );
        unsafe {
            close_provider(ptr::null_mut(), provider);
        }
        let _ = std::fs::remove_dir_all(root);
    }


    struct DoneSignal {
        done: Mutex<bool>,
        ready: std::sync::Condvar,
    }

    unsafe extern "system" fn completion_callback(block: *mut XAsyncBlock) {
        let signal = unsafe { (*block).context.cast::<DoneSignal>() };
        let signal = unsafe { &*signal };
        let mut done = signal
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        signal.ready.notify_all();
    }

    fn wait_async(block: &mut XAsyncBlock, signal: &DoneSignal) {
        let done = signal
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (done, timeout) = signal
            .ready
            .wait_timeout_while(done, std::time::Duration::from_secs(10), |done| !*done)
            .unwrap();
        assert!(*done, "async callback timed out after {:?}", timeout);
        let _ = block;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    #[test]
    fn async_com_round_trip_with_official_xthreading() {
        let _config_guard = TEST_CONFIG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "bloader-cloud-async-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let config = crate::config::Config {
            enable_custom_cloud_saves: true,
            custom_cloud_saves_isolate_users: false, // The COM fixture supplies a null XUser.
            custom_cloud_saves_root: root.to_string_lossy().into_owned(),
            custom_cloud_saves_quota_mb: 64,
            ..crate::config::Config::default()
        };
        super::super::update_config(&config);

        let module_name: Vec<u16> = "xgameruntime.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe { LoadLibraryW(module_name.as_ptr()) };
        if module.is_null() {
            eprintln!("skipping async COM test: xgameruntime.dll is unavailable");
            return;
        }
        let query_api = unsafe { GetProcAddress(module, b"QueryApiImpl\0".as_ptr()) };
        let initialize_api = unsafe { GetProcAddress(module, b"InitializeApiImpl\0".as_ptr()) };
        if query_api.is_null() || initialize_api.is_null() {
            eprintln!("skipping async COM test: official runtime exports are unavailable");
            return;
        }
        let initialize: unsafe extern "system" fn(u32, u32) -> i32 =
            unsafe { mem::transmute(initialize_api) };
        let init_status = unsafe { initialize(10002, 7874) };
        if init_status != 0 {
            eprintln!("skipping async COM test: InitializeApiImpl failed: {init_status:#x}");
            return;
        }
        if !crate::bootstrap::xuser_bridge::set_test_original_query(query_api as usize) {
            eprintln!("skipping async COM test: official trampoline already initialized");
            return;
        }

        let mut make_block = || {
            let signal = Box::new(DoneSignal {
                done: Mutex::new(false),
                ready: std::sync::Condvar::new(),
            });
            let signal_ptr = Box::into_raw(signal);
            let block = XAsyncBlock {
                queue: ptr::null_mut(),
                context: signal_ptr.cast(),
                callback: Some(completion_callback),
                internal: [0; 4],
            };
            (block, signal_ptr)
        };

        let config_id = std::ffi::CString::new("SCID-async").unwrap();
        let (mut init_block, init_signal) = make_block();
        let status = unsafe {
            initialize_provider_async(
                ptr::null_mut(),
                ptr::null_mut(),
                config_id.as_ptr(),
                1,
                &mut init_block,
            )
        };
        assert_eq!(status, S_OK);
        unsafe { wait_async(&mut init_block, &*init_signal) };
        let mut provider = ptr::null_mut();
        assert_eq!(
            unsafe {
                initialize_provider_result(ptr::null_mut(), &mut init_block, &mut provider)
            },
            S_OK
        );
        assert!(!provider.is_null());
        unsafe { drop(Box::from_raw(init_signal)) };

        let (mut quota_block, quota_signal) = make_block();
        assert_eq!(
            unsafe {
                get_remaining_quota_async(ptr::null_mut(), provider, &mut quota_block)
            },
            S_OK
        );
        unsafe { wait_async(&mut quota_block, &*quota_signal) };
        let mut quota = 0i64;
        assert_eq!(
            unsafe {
                get_remaining_quota_result(
                    ptr::null_mut(),
                    &mut quota_block,
                    &mut quota,
                )
            },
            S_OK
        );
        assert_eq!(quota as u64, 64 * 1024 * 1024);
        unsafe { drop(Box::from_raw(quota_signal)) };

        let container_name = std::ffi::CString::new("WORLDasync").unwrap();
        let mut container = ptr::null_mut();
        assert_eq!(
            unsafe {
                create_container(
                    ptr::null_mut(),
                    provider,
                    container_name.as_ptr(),
                    &mut container,
                )
            },
            S_OK
        );
        let display_name = std::ffi::CString::new("Async World").unwrap();
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe {
                create_update(
                    ptr::null_mut(),
                    container,
                    display_name.as_ptr(),
                    &mut update,
                )
            },
            S_OK
        );
        let blob_name = b"level.dat\0";
        let mut payload = vec![1u8, 2, 3, 4, 5];
        assert_eq!(
            unsafe {
                submit_blob_write(
                    ptr::null_mut(),
                    update,
                    blob_name.as_ptr().cast(),
                    payload.as_mut_ptr(),
                    payload.len(),
                )
            },
            S_OK
        );
        let (mut update_block, update_signal) = make_block();
        assert_eq!(
            unsafe {
                submit_update_async(ptr::null_mut(), update, &mut update_block)
            },
            S_OK
        );
        unsafe { wait_async(&mut update_block, &*update_signal) };
        assert_eq!(
            unsafe { submit_update_result(ptr::null_mut(), &mut update_block) },
            S_OK
        );
        unsafe {
            drop(Box::from_raw(update_signal));
            close_update(ptr::null_mut(), update);
        }

        let name_ptrs = [blob_name.as_ptr().cast::<c_char>()];
        let (mut read_block, read_signal) = make_block();
        assert_eq!(
            unsafe {
                read_blob_data_async(
                    ptr::null_mut(),
                    container,
                    name_ptrs.as_ptr(),
                    1,
                    &mut read_block,
                )
            },
            S_OK
        );
        unsafe { wait_async(&mut read_block, &*read_signal) };
        let mut result_size = 0usize;
        assert_eq!(
            unsafe {
                xasync::get_result_size(&mut read_block, &mut result_size)
            },
            S_OK
        );
        assert!(result_size >= std::mem::size_of::<XGameSaveBlob>() + payload.len() + 10 + 4);
        let mut read_buffer = vec![0u64; result_size.div_ceil(8)];
        let mut count = 0u32;
        assert_eq!(
            unsafe {
                read_blob_data_result(
                    ptr::null_mut(),
                    &mut read_block,
                    read_buffer.len() * 8,
                    read_buffer.as_mut_ptr().cast(),
                    &mut count,
                )
            },
            S_OK
        );
        assert_eq!(count, 1);
        unsafe {
            let entry = &*read_buffer.as_ptr().cast::<XGameSaveBlob>();
            assert_eq!(entry.info.size, payload.len() as u32);
            assert_eq!(CStr::from_ptr(entry.info.name).to_str().unwrap(), "level.dat");
            assert_eq!(
                std::slice::from_raw_parts(entry.data, payload.len()),
                payload.as_slice()
            );
            drop(Box::from_raw(read_signal));
        }

        let (mut delete_block, delete_signal) = make_block();
        assert_eq!(
            unsafe {
                delete_container_async(
                    ptr::null_mut(),
                    provider,
                    container_name.as_ptr(),
                    &mut delete_block,
                )
            },
            S_OK
        );
        unsafe { wait_async(&mut delete_block, &*delete_signal) };
        assert_eq!(
            unsafe { delete_container_result(ptr::null_mut(), &mut delete_block) },
            S_OK
        );
        unsafe {
            drop(Box::from_raw(delete_signal));
            close_container(ptr::null_mut(), container);
            close_provider(ptr::null_mut(), provider);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
