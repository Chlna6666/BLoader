use std::fs::{self, File, OpenOptions};
use std::fmt::Write as _;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::slice;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use chrono::Local;
use serde::Serialize;
use windows::Win32::Foundation::{GetLastError, HMODULE, SetLastError};
use windows::Win32::System::Diagnostics::Debug::{
    ADDRESS64, AddVectoredExceptionHandler, AddrModeFlat, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_EXECUTE_HANDLER, EXCEPTION_POINTERS, IMAGEHLP_LINEW64, KDHELP64,
    MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE, MiniDumpNormal,
    MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithThreadInfo, MiniDumpWriteDump,
    RtlCaptureStackBackTrace, STACKFRAME64, SYMOPT_DEFERRED_LOADS,
    SYMOPT_LOAD_LINES, SYMOPT_UNDNAME, SetUnhandledExceptionFilter, StackWalk64,
    SymFunctionTableAccess64, SymGetLineFromAddrW64, SymGetModuleBase64, SymInitializeW,
    SymSetOptions,
};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModules, GetModuleInformation, MODULEINFO,
};
#[cfg(target_arch = "x86_64")]
use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_AMD64 as IMAGE_FILE_MACHINE_NATIVE;
#[cfg(target_arch = "aarch64")]
use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_ARM64 as IMAGE_FILE_MACHINE_NATIVE;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId,
};
use windows::core::PCWSTR;

use crate::platform::{
    build_info, error_dialog, file_io_policy, logging, mod_diagnostics, native_stdio,
};

static CRASH_HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);
static CRASH_DIALOG_SHOWN: AtomicBool = AtomicBool::new(false);
static CAPTURE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LAST_REPORT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static LAST_EXCEPTION_SIGNATURE: AtomicU64 = AtomicU64::new(0);
static SYMBOLS_READY: OnceLock<bool> = OnceLock::new();
static EXTERNAL_LOGGER_STARTED: AtomicBool = AtomicBool::new(false);
static CRASH_CAPTURE_ENABLED: AtomicBool = AtomicBool::new(true);
// First-chance observations are evidence, not proof of a fatal exception.
// This pre-opened file is only written with a fixed-size stack buffer in VEH;
// do not call DbgHelp, heap allocation or MiniDumpWriteDump in the handler.
struct PassiveGameExceptionWitness {
    file: File,
    exe_base: usize,
    exe_end: usize,
    loader_base: usize,
    loader_end: usize,
}
static GAME_EXCEPTION_WITNESS: OnceLock<PassiveGameExceptionWitness> = OnceLock::new();
static GAME_EXCEPTION_WRITING: AtomicBool = AtomicBool::new(false);
static GAME_EXCEPTION_COUNT: AtomicU64 = AtomicU64::new(0);
const MAX_WITNESS_RECORDS: u64 = 1024;

struct FixedExceptionLine {
    data: [u8; 512],
    len: usize,
}
impl std::fmt::Write for FixedExceptionLine {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        let end = self.len.checked_add(value.len()).ok_or(std::fmt::Error)?;
        let Some(target) = self.data.get_mut(self.len..end) else {
            return Err(std::fmt::Error);
        };
        target.copy_from_slice(value.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn is_tracked_fatal_exception(code: u32) -> bool {
    matches!(
        code,
        0xC000_0005 // STATUS_ACCESS_VIOLATION
            | 0xC000_0006 // STATUS_IN_PAGE_ERROR
            | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
            | 0xC000_0025 // STATUS_NONCONTINUABLE_EXCEPTION
            | 0xC000_0094 // STATUS_INTEGER_DIVIDE_BY_ZERO
            | 0xC000_0096 // STATUS_PRIVILEGED_INSTRUCTION
            | 0xC000_00FD // STATUS_STACK_OVERFLOW
            | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN / fast-fail
            | 0xC000_041D // STATUS_ASSERTION_FAILURE
            | 0xC000_0602 // STATUS_FAIL_FAST_EXCEPTION
            | 0x4000_0015 // STATUS_FATAL_APP_EXIT
    )
}

fn module_range(module: HMODULE) -> Option<(usize, usize)> {
    if module.is_invalid() {
        return None;
    }
    let mut info = MODULEINFO::default();
    if unsafe {
        GetModuleInformation(
            GetCurrentProcess(),
            module,
            &mut info,
            std::mem::size_of::<MODULEINFO>() as u32,
        )
    }
    .is_err()
    {
        return None;
    }
    let base = info.lpBaseOfDll as usize;
    let end = base.checked_add(info.SizeOfImage as usize)?;
    Some((base, end))
}

/// Install a non-invasive crash witness for the game's executable before
/// third-party exception filters take ownership. It must not replace
/// LeviLamina's unhandled filter or claim a recoverable first-chance AV was fatal.
pub fn enable_passive_game_exception_observer() {
    if GAME_EXCEPTION_WITNESS.get().is_some() || !file_io_policy::writes_allowed() {
        return;
    }
    let Ok(exe) = (unsafe { GetModuleHandleW(PCWSTR::null()) }) else {
        return;
    };
    let Some((exe_base, exe_end)) = module_range(exe) else {
        return;
    };
    let loader = HMODULE(crate::platform::utils::loader_module_handle() as *mut _);
    let (loader_base, loader_end) = module_range(loader).unwrap_or((0, 0));
    let output = prepare_crash_dir().join(format!(
        "crash-first-chance-witness-{}.log",
        Local::now().format("%Y%m%d-%H%M%S-%3f")
    ));
    match OpenOptions::new().create(true).append(true).open(&output) {
        Ok(file) => {
            if GAME_EXCEPTION_WITNESS.set(PassiveGameExceptionWitness {
                file,
                exe_base,
                exe_end,
                loader_base,
                loader_end,
            }).is_ok() {
                logging::scoped_info_message(
                    "crash-report",
                    &format!(
                        "Passive Minecraft exception witness active; first-chance only, does not replace external crash handlers; path={}",
                        output.display()
                    ),
                );
            }
        }
        Err(error) => logging::scoped_warn_message(
            "crash-report",
            &format!("Passive Minecraft exception witness unavailable: {error}"),
        ),
    }
}

pub fn set_capture_enabled(enabled: bool) {
    CRASH_CAPTURE_ENABLED.store(enabled, Ordering::Release);
}

unsafe fn observe_first_chance_game_exception(exception: *const EXCEPTION_POINTERS) {
    if !CRASH_CAPTURE_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let Some(witness) = GAME_EXCEPTION_WITNESS.get() else { return };
    if exception.is_null() || (*exception).ExceptionRecord.is_null() {
        return;
    }
    let record = &*(*exception).ExceptionRecord;
    let code = record.ExceptionCode.0 as u32;
    let fault = record.ExceptionAddress as usize;
    if !is_tracked_fatal_exception(code) {
        return;
    }
    if GAME_EXCEPTION_COUNT.fetch_add(1, Ordering::Relaxed) >= MAX_WITNESS_RECORDS {
        return;
    }
    // Avoid callback reentry while writing the tiny append-only witness record.
    if GAME_EXCEPTION_WRITING.swap(true, Ordering::AcqRel) {
        return;
    }
    let last_error = GetLastError();
    let mut line = FixedExceptionLine {
        data: [0u8; 512],
        len: 0,
    };
    let access = if record.NumberParameters >= 1 {
        record.ExceptionInformation[0] as u64
    } else {
        u64::MAX
    };
    let target = if record.NumberParameters >= 2 {
        record.ExceptionInformation[1] as u64
    } else {
        u64::MAX
    };
    #[cfg(target_arch = "x86_64")]
    let (rip, rsp, rbp) = if (*exception).ContextRecord.is_null() {
        (0usize, 0usize, 0usize)
    } else {
        let context = &*(*exception).ContextRecord;
        (context.Rip as usize, context.Rsp as usize, context.Rbp as usize)
    };
    #[cfg(target_arch = "aarch64")]
    let (pc, sp, fp) = if (*exception).ContextRecord.is_null() {
        (0usize, 0usize, 0usize)
    } else {
        let context = &*(*exception).ContextRecord;
        (context.Pc as usize, context.Sp as usize, context.Anonymous.X[29] as usize)
    };
    let _ = write!(
        &mut line,
        "phase=first_chance code=0x{code:08X} flags=0x{:08X} thread={} fault=0x{fault:X} ",
        record.ExceptionFlags,
        GetCurrentThreadId(),
    );
    match fault.checked_sub(witness.exe_base)
        .filter(|_| witness.exe_base != 0 && fault < witness.exe_end)
    {
        Some(rva) => { let _ = write!(&mut line, "exe_rva=0x{rva:X} "); }
        None => { let _ = line.write_str("exe_rva=- "); }
    }
    match fault.checked_sub(witness.loader_base)
        .filter(|_| witness.loader_base != 0 && fault < witness.loader_end)
    {
        Some(rva) => { let _ = write!(&mut line, "loader_rva=0x{rva:X} "); }
        None => { let _ = line.write_str("loader_rva=- "); }
    }
    #[cfg(target_arch = "x86_64")]
    let _ = write!(
        &mut line,
        "access={access} target=0x{target:X} rip=0x{rip:X} rsp=0x{rsp:X} rbp=0x{rbp:X}\r\n",
    );
    #[cfg(target_arch = "aarch64")]
    let _ = write!(
        &mut line,
        "access={access} target=0x{target:X} pc=0x{pc:X} sp=0x{sp:X} fp=0x{fp:X}\r\n",
    );
    let mut handle = &witness.file;
    let _ = handle.write_all(&line.data[..line.len]);
    SetLastError(last_error);
    GAME_EXCEPTION_WRITING.store(false, Ordering::Release);
}


#[derive(Clone, Debug, Serialize)]
struct CrashAttribution {
    owner_type: String,
    mod_id: Option<String>,
    mod_name: Option<String>,
    mod_version: Option<String>,
    mod_kind: Option<String>,
    mod_path: Option<String>,
    active_phase: Option<String>,
    confidence: String,
    reason: String,
    /// Distinct Mod identities that appear in the crash stack, in first-appearance
    /// order. Populated when a crash inside the game or another DLL still has Mod
    /// frames on the stack, which is the strongest hint of the causing Mod.
    suspect_mods: Vec<String>,
    /// Stack frame index of the first Mod-owned frame, when any.
    mod_stack_frame: Option<usize>,
}

#[derive(Debug, Serialize)]
struct CrashJsonReport {
    timestamp: String,
    loader_version: String,
    phase: String,
    process_id: u32,
    thread_id: u32,
    exception_code: String,
    exception_flags: String,
    exception_address: String,
    exception_module: String,
    exception_symbol: String,
    exception_parameters: String,
    attribution: CrashAttribution,
    active_context: String,
    active_stdio: String,
    mod_inventory: String,
    recent_mod_events: String,
    loaded_modules: String,
    registers: String,
    stack: String,
    text_report: String,
    minidump: String,
}

struct CaptureGuard;

impl CaptureGuard {
    fn enter() -> Option<Self> {
        CAPTURE_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

type InvalidParameterHandler = unsafe extern "C" fn(*const u16, *const u16, *const u16, u32, usize);
type PurecallHandler = unsafe extern "C" fn();

unsafe extern "C" {
    fn _set_invalid_parameter_handler(
        handler: Option<InvalidParameterHandler>,
    ) -> Option<InvalidParameterHandler>;
    fn _set_purecall_handler(handler: Option<PurecallHandler>) -> Option<PurecallHandler>;
}

unsafe extern "system" fn stackwalk_function_table_access(
    process: windows::Win32::Foundation::HANDLE,
    address: u64,
) -> *mut core::ffi::c_void {
    SymFunctionTableAccess64(process, address)
}

unsafe extern "system" fn stackwalk_get_module_base(
    process: windows::Win32::Foundation::HANDLE,
    address: u64,
) -> u64 {
    SymGetModuleBase64(process, address)
}

pub fn install_early() {
    install_handlers("dllmain-before-native-preload");
}

pub fn install() {
    install_handlers("bootstrap");
}

fn install_handlers(source: &str) {
    if CRASH_HANDLER_INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        unsafe {
            let _ = AddVectoredExceptionHandler(1, Some(vectored_exception_handler));
            let _ = _set_invalid_parameter_handler(Some(invalid_parameter_handler));
            let _ = _set_purecall_handler(Some(purecall_handler));
        }
        logging::write_bootstrap_marker(&format!(
            "crash_report.handlers.installed source={source} version={}",
            build_info::VERSION
        ));
    }
    rearm_unhandled_filter(source);
}

pub fn rearm_unhandled_filter(reason: &str) {
    unsafe {
        let _ = SetUnhandledExceptionFilter(Some(top_level_exception_filter));
    }
    logging::write_bootstrap_marker(&format!(
        "crash_report.unhandled_filter.armed reason={reason}"
    ));
}

pub fn spawn_external_logger(module_handle: usize) {
    if !CRASH_CAPTURE_ENABLED.load(Ordering::Acquire) {
        logging::write_bootstrap_marker(
            "crash_report.external_logger.skipped reason=config-disabled",
        );
        return;
    }
    // LeviLamina ships its own exception/crash capture (Raw SEH, stack and
    // dump ownership). The external debugger would only compete with it.
    if crate::bootstrap::preloader_proxy::is_module_present("LeviLamina.dll") {
        logging::write_bootstrap_marker(
            "crash_report.external_logger.skipped reason=levilamina-present",
        );
        return;
    }
    if file_io_policy::legacy_uwp_no_write() {
        logging::write_bootstrap_marker(
            "crash_report.external_logger.skipped reason=legacy-uwp-no-file-write",
        );
        return;
    }

    if EXTERNAL_LOGGER_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let Some(logger_path) = external_logger_path(module_handle) else {
        logging::write_bootstrap_marker("crash_report.external_logger.missing");
        return;
    };

    let out_dir = prepare_crash_dir();
    let pid = unsafe { GetCurrentProcessId() };
    let game_version = crate::platform::file_io_policy::host_version().unwrap_or("unknown");
    match Command::new(&logger_path)
        .arg("--pid")
        .arg(pid.to_string())
        .arg("--out")
        .arg(out_dir.as_os_str())
        .arg("--loader-version")
        .arg(build_info::VERSION)
        .arg("--game-version")
        .arg(game_version)
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
    {
        Ok(_) => logging::write_bootstrap_marker(&format!(
            "crash_report.external_logger.started pid={} path={}",
            pid,
            logger_path.display()
        )),
        Err(error) => {
            EXTERNAL_LOGGER_STARTED.store(false, Ordering::SeqCst);
            logging::warn_message(&format!(
                "Failed to start external crash logger: {} ({})",
                logger_path.display(),
                error
            ));
        }
    }
}

unsafe extern "system" fn vectored_exception_handler(exception: *mut EXCEPTION_POINTERS) -> i32 {
    // Observe game-owned AVs without claiming they are unhandled. An external
    // CrashLogger remains responsible for the definitive dump and stack.
    observe_first_chance_game_exception(exception);
    if should_capture_veh_exception(exception) {
        capture_exception(exception, "veh", false);
    }
    EXCEPTION_CONTINUE_SEARCH
}

unsafe extern "system" fn top_level_exception_filter(exception: *const EXCEPTION_POINTERS) -> i32 {
    capture_exception(exception, "seh", true);
    EXCEPTION_EXECUTE_HANDLER
}

unsafe extern "C" fn invalid_parameter_handler(
    expression: *const u16,
    function: *const u16,
    file: *const u16,
    line: u32,
    _reserved: usize,
) {
    let details = format!(
        "expression={}\r\nfunction={}\r\nfile={}\r\nline={}",
        wide_ptr_to_string(expression),
        wide_ptr_to_string(function),
        wide_ptr_to_string(file),
        line
    );
    capture_manual_failure("invalid-parameter", "CRT invalid parameter", &details, true);
}

unsafe extern "C" fn purecall_handler() {
    capture_manual_failure("purecall", "CRT pure virtual function call", "", true);
}

unsafe fn capture_exception(exception: *const EXCEPTION_POINTERS, phase: &str, show_dialog: bool) {
    if !CRASH_CAPTURE_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let Some(_capture_guard) = CaptureGuard::enter() else {
        return;
    };

    if file_io_policy::legacy_uwp_no_write() {
        let code = exception_code(exception);
        let address = exception_address(exception);
        let thread_id = GetCurrentThreadId();
        let module = module_path_from_address(address);
        logging::emergency_error_message(
            "loader",
            &format!(
                "CRASH_CAPTURED_NO_FILE | phase={phase} | code=0x{code:08X} | address=0x{address:X} | module={module} | thread={thread_id} | file_io=disabled"
            ),
        );
        if show_dialog
            && CRASH_DIALOG_SHOWN
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            error_dialog::show_fatal_error(
                "BLoader Mod Crash",
                "A crash was captured, but file crash reports are disabled for Minecraft 1.17/1.18/1.19 legacy UWP hosts.",
            );
        }
        return;
    }

    let report_dir = prepare_crash_dir();
    let timestamp = Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let exception_code = exception_code(exception);
    let exception_flags = exception_flags(exception);
    let exception_address = exception_address(exception);
    let thread_id = GetCurrentThreadId();
    let signature = crash_signature(exception_code, exception_address, thread_id);
    if phase == "seh" && LAST_EXCEPTION_SIGNATURE.load(Ordering::SeqCst) == signature {
        if show_dialog
            && CRASH_DIALOG_SHOWN
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let last_report = LAST_REPORT
                .get_or_init(|| Mutex::new(None))
                .try_lock()
                .ok()
                .and_then(|value| (*value).clone())
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<report-path-unavailable>".to_string());
            error_dialog::show_fatal_error(
                "BLoader Mod Crash",
                &format!(
                    "The exception was captured by the early vectored handler.\n\nReport: {last_report}"
                ),
            );
        }
        return;
    }
    let exception_module = module_path_from_address(exception_address);
    let loader_lock_sensitive = mod_diagnostics::active_scope_for_thread(thread_id).is_some();
    let exception_symbol = if loader_lock_sensitive {
        raw_address_description(exception_address)
    } else {
        symbolize_address(exception_address)
    };
    let stack_frames = exception_frame_addresses(exception, loader_lock_sensitive);
    let stack_trace = format_stack_frames(&stack_frames, loader_lock_sensitive);
    let attribution =
        determine_attribution(thread_id, exception_address, &exception_module, &stack_frames);
    let loaded_modules = loaded_modules_text();
    let owner_slug = attribution
        .mod_id
        .as_deref()
        .map(sanitize_file_component)
        .unwrap_or_else(|| "unresolved".to_string());
    let report_path = report_dir.join(format!("crash-{phase}-{owner_slug}-{timestamp}.txt"));
    let json_path = report_dir.join(format!("crash-{phase}-{owner_slug}-{timestamp}.json"));
    let dump_path = report_dir.join(format!("crash-{phase}-{owner_slug}-{timestamp}.dmp"));

    let register_dump = register_dump(exception);
    let parameters = exception_parameters(exception);
    let active_context = mod_diagnostics::active_context_text();
    let active_stdio = native_stdio::active_capture_output(thread_id, 128 * 1024);
    let mod_inventory = mod_diagnostics::inventory_text();
    let recent_mod_events = mod_diagnostics::recent_events_text(96);
    let owner_text = attribution_text(&attribution);
    let message = format!(
        "Unhandled exception 0x{exception_code:08X} at 0x{exception_address:X}\nowner={}\nphase={phase}\nreport={}\ndump={}",
        attribution
            .mod_name
            .as_deref()
            .unwrap_or("unresolved"),
        report_path.display(),
        dump_path.display()
    );

    let text = format!(
        "timestamp={}\r\nloader_version={}\r\nloader_profile={}\r\nphase={}\r\nprocess_id={}\r\nthread_id={}\r\nexception_code=0x{exception_code:08X}\r\nexception_flags=0x{exception_flags:08X}\r\nexception_address=0x{exception_address:X}\r\nexception_module={}\r\nexception_symbol={}\r\nreport={}\r\njson={}\r\ndump={}\r\n\r\n[attribution]\r\n{}\r\n\r\n[exception_parameters]\r\n{}\r\n\r\n[active_mod_scopes]\r\n{}\r\n\r\n[active_preload_stdio]\r\n{}\r\n\r\n[mod_inventory]\r\n{}\r\n\r\n[recent_mod_lifecycle]\r\n{}\r\n\r\n[loaded_modules]\r\n{}\r\n\r\n[registers]\r\n{}\r\n\r\n[stack]\r\n{}\r\n",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        build_info::VERSION,
        build_info::PROFILE,
        phase,
        GetCurrentProcessId(),
        thread_id,
        exception_module,
        exception_symbol,
        report_path.display(),
        json_path.display(),
        dump_path.display(),
        owner_text,
        parameters,
        active_context,
        active_stdio,
        mod_inventory,
        recent_mod_events,
        loaded_modules,
        register_dump,
        stack_trace,
    );
    write_report(&report_path, &text);

    let json_report = CrashJsonReport {
        timestamp: Local::now().to_rfc3339(),
        loader_version: build_info::VERSION.to_string(),
        phase: phase.to_string(),
        process_id: GetCurrentProcessId(),
        thread_id,
        exception_code: format!("0x{exception_code:08X}"),
        exception_flags: format!("0x{exception_flags:08X}"),
        exception_address: format!("0x{exception_address:X}"),
        exception_module: exception_module.clone(),
        exception_symbol: exception_symbol.clone(),
        exception_parameters: parameters.clone(),
        attribution: attribution.clone(),
        active_context: active_context.clone(),
        active_stdio: active_stdio.clone(),
        mod_inventory: mod_inventory.clone(),
        recent_mod_events: recent_mod_events.clone(),
        loaded_modules: loaded_modules.clone(),
        registers: register_dump.clone(),
        stack: stack_trace.clone(),
        text_report: report_path.display().to_string(),
        minidump: dump_path.display().to_string(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&json_report) {
        let _ = fs::write(&json_path, bytes);
    }

    let dump_result = write_minidump(&dump_path, exception);
    LAST_EXCEPTION_SIGNATURE.store(signature, Ordering::SeqCst);
    if let Ok(mut last_report) = LAST_REPORT.get_or_init(|| Mutex::new(None)).try_lock() {
        *last_report = Some(report_path.clone());
    }

    if let Some(identity) = attribution_identity(&attribution) {
        mod_diagnostics::mark_crashed(
            &identity,
            phase,
            &format!(
                "code=0x{exception_code:08X} address=0x{exception_address:X} module={exception_module} report={}",
                report_path.display()
            ),
        );
    }

    let scope = attribution
        .mod_name
        .as_deref()
        .map(|name| format!("mod:{name}"))
        .unwrap_or_else(|| "loader".to_string());
    logging::emergency_error_message(&scope, "CRASH_CAPTURED");
    for detail_line in [
        format!(
            "owner={}",
            attribution.mod_name.as_deref().unwrap_or("unresolved")
        ),
        format!("confidence={}", attribution.confidence),
        format!("reason={}", attribution.reason),
        format!("phase={phase}"),
        format!("code=0x{exception_code:08X}"),
        format!("address=0x{exception_address:X}"),
        format!("module={exception_module}"),
        format!("thread={thread_id}"),
        format!("report={}", report_path.display()),
        format!(
            "dump={} dump_ok={}",
            dump_path.display(),
            dump_result.is_ok()
        ),
    ] {
        logging::emergency_error_message(&scope, &detail_line);
    }
    logging::write_bootstrap_marker(&format!(
        "crash_report.captured phase={phase} owner={} code=0x{exception_code:08X} address=0x{exception_address:X} report={}",
        attribution.mod_name.as_deref().unwrap_or("unresolved"),
        report_path.display(),
    ));

    if show_dialog
        && CRASH_DIALOG_SHOWN
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        error_dialog::show_fatal_error("BLoader Mod Crash", &message);
    }
}

unsafe fn should_capture_veh_exception(exception: *const EXCEPTION_POINTERS) -> bool {
    if exception.is_null() || (*exception).ExceptionRecord.is_null() {
        return false;
    }

    let record = &*(*exception).ExceptionRecord;
    let code = record.ExceptionCode.0 as u32;
    let flags = record.ExceptionFlags;
    // VEH sees first-chance exceptions before SEH can handle them. A fault
    // inside libHttpClient (even while a BLoader callback is active) is not
    // proof of an unhandled crash. Writing a dump here re-enters loader and
    // allocator code inside the exception handler, risking a secondary fault.
    // Let the last-chance handler or external CrashLogger capture cross-DLL
    // failures; keep stack-based attribution for their reports.
    if flags & 0x1 == 0 {
        return false;
    }
    let address = record.ExceptionAddress as usize;
    let module = module_path_from_address(address).to_ascii_lowercase();

    if matches!(code, 0xE0000001 | 0xE06D7363) {
        return false;
    }

    let fatal = matches!(
        code,
        0x40000015
            | 0x80000003
            | 0xC0000005
            | 0xC000001D
            | 0xC0000025
            | 0xC0000094
            | 0xC0000096
            | 0xC00000FD
            | 0xC0000409
            | 0xC000041D
            | 0xC0000602
    );

    if !fatal {
        return false;
    }

    // Do not preempt external CrashLogger for faults in LeviLamina or
    // Minecraft. The BLoader handler only snapshots its own noncontinuable
    // failures; native runtime faults belong to the runtime's last-chance
    // exception filter. BLoader-owned runtime modules and every Mod DLL under
    // a mods directory are captured here as well.
    module.ends_with("bloader.dll")
        || module.contains("\\mods\\")
        || module.contains("/mods/")
}

fn crash_signature(code: u32, address: usize, thread_id: u32) -> u64 {
    (address as u64).rotate_left(17) ^ ((code as u64) << 32) ^ thread_id as u64
}

fn determine_attribution(
    thread_id: u32,
    exception_address: usize,
    exception_module: &str,
    stack_frames: &[usize],
) -> CrashAttribution {
    if let Some(scope) = mod_diagnostics::active_scope_for_thread(thread_id) {
        return CrashAttribution {
            owner_type: "mod".to_string(),
            mod_id: Some(scope.identity.id.clone()),
            mod_name: Some(scope.identity.name.clone()),
            mod_version: scope.identity.version.clone(),
            mod_kind: Some(scope.identity.kind.clone()),
            mod_path: Some(scope.identity.dll_path.clone()),
            active_phase: Some(scope.phase.clone()),
            confidence: "high".to_string(),
            reason: format!(
                "exception occurred while BLoader was executing the Mod scope on thread {}",
                scope.thread_id
            ),
            suspect_mods: vec![scope.identity.id.clone()],
            mod_stack_frame: None,
        };
    }

    if let Some(identity) = mod_diagnostics::identify_address(exception_address) {
        return CrashAttribution {
            owner_type: "mod".to_string(),
            mod_id: Some(identity.id.clone()),
            mod_name: Some(identity.name.clone()),
            mod_version: identity.version.clone(),
            mod_kind: Some(identity.kind.clone()),
            mod_path: Some(identity.dll_path.clone()),
            active_phase: None,
            confidence: "high".to_string(),
            reason: "faulting instruction address belongs to the registered Mod module".to_string(),
            suspect_mods: vec![identity.id.clone()],
            mod_stack_frame: None,
        };
    }

    // The crash landed outside any registered Mod, but Mod frames may still be
    // on the stack: a Mod handed the game a corrupted callback/pointer and the
    // game faulted later. Surface those frames as the prime suspects.
    let mut suspect_mods: Vec<String> = Vec::new();
    let mut first_mod_frame: Option<(usize, mod_diagnostics::ModIdentity)> = None;
    for (index, address) in stack_frames.iter().enumerate() {
        if let Some(identity) = mod_diagnostics::identify_address(*address) {
            if !suspect_mods.contains(&identity.id) {
                suspect_mods.push(identity.id.clone());
            }
            if first_mod_frame.is_none() {
                first_mod_frame = Some((index, identity));
            }
        }
    }

    if let Some((frame_index, identity)) = first_mod_frame {
        return CrashAttribution {
            owner_type: "mod-in-stack".to_string(),
            mod_id: Some(identity.id.clone()),
            mod_name: Some(identity.name.clone()),
            mod_version: identity.version.clone(),
            mod_kind: Some(identity.kind.clone()),
            mod_path: Some(identity.dll_path.clone()),
            active_phase: None,
            confidence: "medium".to_string(),
            reason: format!(
                "faulting address is outside the Mod, but Mod frame #{frame_index} is on the crash stack"
            ),
            suspect_mods,
            mod_stack_frame: Some(frame_index),
        };
    }

    // A native library can crash while processing a pointer or callback passed
    // through the loader. Preserve BLoader frames as suspects even when RIP is
    // in libHttpClient, the game, or another native dependency.
    let loader_frame = stack_frames.iter().enumerate().find_map(|(index, address)| {
        let module = module_path_from_address(*address).to_ascii_lowercase();
        module.ends_with("bloader.dll").then_some(index)
    });
    if let Some(frame_index) = loader_frame {
        return CrashAttribution {
            owner_type: "loader-in-native-stack".to_string(),
            mod_id: None,
            mod_name: None,
            mod_version: None,
            mod_kind: None,
            mod_path: None,
            active_phase: Some(if crate::network::inside_game_callback() {
                "cosmetics-winhttp-game-callback".to_string()
            } else {
                "native-interop".to_string()
            }),
            confidence: "medium".to_string(),
            reason: format!(
                "native exception in {} with BLoader frame #{}; inspect hook callbacks and handle lifetime (stack presence does not prove causality)",
                exception_module, frame_index
            ),
            suspect_mods,
            mod_stack_frame: None,
        };
    }

    if crate::network::inside_game_callback() {
        return CrashAttribution {
            owner_type: "loader-hook-callback".to_string(),
            mod_id: None,
            mod_name: None,
            mod_version: None,
            mod_kind: None,
            mod_path: None,
            active_phase: Some("cosmetics-winhttp-game-callback".to_string()),
            confidence: "medium".to_string(),
            reason: format!(
                "a native fault in {} occurred while BLoader was invoking a WinHTTP game callback; the hook and caller contract are suspects, not a proven fault owner",
                exception_module
            ),
            suspect_mods,
            mod_stack_frame: None,
        };
    }

    CrashAttribution {
        owner_type: if is_loader_or_mod_module(&exception_module.to_ascii_lowercase()) {
            "loader-or-unregistered-mod".to_string()
        } else {
            "unresolved".to_string()
        },
        mod_id: None,
        mod_name: None,
        mod_version: None,
        mod_kind: None,
        mod_path: None,
        active_phase: None,
        confidence: "low".to_string(),
        reason: "no active Mod scope and the faulting address did not match a registered Mod".to_string(),
        suspect_mods,
        mod_stack_frame: None,
    }
}

fn attribution_text(attribution: &CrashAttribution) -> String {
    format!(
        "owner_type={}\r\nmod_id={}\r\nmod_name={}\r\nmod_version={}\r\nmod_kind={}\r\nmod_path={}\r\nactive_phase={}\r\nconfidence={}\r\nreason={}\r\nsuspect_mods={}\r\nmod_stack_frame={}",
        attribution.owner_type,
        attribution.mod_id.as_deref().unwrap_or("none"),
        attribution.mod_name.as_deref().unwrap_or("none"),
        attribution.mod_version.as_deref().unwrap_or("unknown"),
        attribution.mod_kind.as_deref().unwrap_or("unknown"),
        attribution.mod_path.as_deref().unwrap_or("none"),
        attribution.active_phase.as_deref().unwrap_or("none"),
        attribution.confidence,
        attribution.reason,
        attribution.suspect_mods.join(","),
        attribution
            .mod_stack_frame
            .map(|index| index.to_string())
            .unwrap_or_else(|| "none".to_string()),
    )
}

fn attribution_identity(attribution: &CrashAttribution) -> Option<mod_diagnostics::ModIdentity> {
    let id = attribution.mod_id.as_deref()?;
    mod_diagnostics::find_by_name(id)
}

fn sanitize_file_component(value: &str) -> String {
    if value.is_empty() {
        return "unknown".to_string();
    }
    if value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return value.to_owned();
    }
    let result = value
        .chars()
        .map(|value| {
            if value.is_ascii_alphanumeric() || matches!(value, '-' | '_' | '.') {
                value
            } else {
                '_'
            }
        })
        .collect::<String>();
    if result.is_empty() {
        "unknown".to_string()
    } else {
        result
    }
}

fn is_loader_or_mod_module(module_path: &str) -> bool {
    module_path.ends_with("\\bloader.dll")
        || module_path.ends_with("\\bloader.pdb")
        || module_path.contains("\\mods\\")
        || module_path
            .rsplit('\\')
            .next()
            .map(|name| name.starts_with("bl_") && name.ends_with(".dll"))
            .unwrap_or(false)
}

pub fn capture_rust_panic(details: &str, show_dialog: bool) {
    capture_manual_failure("rust-panic", "Rust panic", details, show_dialog);
}

fn capture_manual_failure(phase: &str, title: &str, details: &str, show_dialog: bool) {
    if !CRASH_CAPTURE_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let Some(_capture_guard) = CaptureGuard::enter() else {
        return;
    };

    if file_io_policy::legacy_uwp_no_write() {
        logging::emergency_error_message(
            "loader",
            &format!(
                "MANUAL_CRASH_CAPTURED_NO_FILE (phase={phase}, title={title}, file_io=disabled)"
            ),
        );
        if show_dialog
            && CRASH_DIALOG_SHOWN
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            error_dialog::show_fatal_error(
                "BLoader Mod Crash",
                &format!(
                    "{title}\n\n{details}\n\nFile crash reports are disabled for Minecraft 1.17/1.18/1.19 legacy UWP hosts."
                ),
            );
        }
        return;
    }

    let report_dir = prepare_crash_dir();
    let timestamp = Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let thread_id = unsafe { GetCurrentThreadId() };
    let active_scope = mod_diagnostics::active_scope_for_thread(thread_id);
    let owner_slug = active_scope
        .as_ref()
        .map(|scope| sanitize_file_component(&scope.identity.id))
        .unwrap_or_else(|| "unresolved".to_string());
    let report_path = report_dir.join(format!("crash-{phase}-{owner_slug}-{timestamp}.txt"));
    let stack_trace = current_stack_trace();
    let symbol_mapping = "enabled when DbgHelp is safe; minidump is authoritative".to_string();
    let active_context = mod_diagnostics::active_context_text();
    let active_stdio = native_stdio::active_capture_output(thread_id, 128 * 1024);
    let mod_inventory = mod_diagnostics::inventory_text();
    let recent_events = mod_diagnostics::recent_events_text(96);
    let text = format!(
        "timestamp={}\r\nloader_version={}\r\nphase={}\r\ntitle={}\r\nprocess_id={}\r\nthread_id={}\r\nowner={}\r\nreport={}\r\n\r\n[symbol_mapping]\r\n{}\r\n\r\n[active_mod_scopes]\r\n{}\r\n\r\n[active_preload_stdio]\r\n{}\r\n\r\n[mod_inventory]\r\n{}\r\n\r\n[recent_mod_lifecycle]\r\n{}\r\n\r\n[details]\r\n{}\r\n\r\n[stack]\r\n{}\r\n",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        build_info::VERSION,
        phase,
        title,
        unsafe { GetCurrentProcessId() },
        thread_id,
        active_scope
            .as_ref()
            .map(|scope| format!("{} ({}) phase={}", scope.identity.name, scope.identity.id, scope.phase))
            .unwrap_or_else(|| "unresolved".to_string()),
        report_path.display(),
        symbol_mapping,
        active_context,
        active_stdio,
        mod_inventory,
        recent_events,
        if details.is_empty() { "<none>" } else { details },
        stack_trace
    );
    write_report(&report_path, &text);

    if let Some(scope) = active_scope.as_ref() {
        mod_diagnostics::mark_crashed(
            &scope.identity,
            phase,
            &format!("{title}: {details} report={}", report_path.display()),
        );
    }
    let log_scope = active_scope
        .as_ref()
        .map(|scope| format!("mod:{}", scope.identity.name))
        .unwrap_or_else(|| "loader".to_string());
    logging::emergency_error_message(&log_scope, "MANUAL_CRASH_CAPTURED");
    for detail_line in [
        format!("phase={phase}"),
        format!("title={title}"),
        format!("report={}", report_path.display()),
    ] {
        logging::emergency_error_message(&log_scope, &detail_line);
    }
    logging::write_bootstrap_marker(&format!(
        "crash_report.manual phase={phase} title={title} report={}",
        report_path.display()
    ));

    if show_dialog
        && CRASH_DIALOG_SHOWN
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        let message = format!("{title}\n\nReport: {}\n\n{details}", report_path.display());
        error_dialog::show_fatal_error("BLoader Mod Crash", &message);
    }
}

unsafe fn write_minidump(
    path: &PathBuf,
    exception: *const EXCEPTION_POINTERS,
) -> windows::core::Result<()> {
    if !file_io_policy::writes_allowed() {
        return Err(windows::core::Error::new(
            windows::core::HRESULT(0x80070005u32 as i32),
            "file writes disabled by legacy UWP policy",
        ));
    }

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| {
            windows::core::Error::new(windows::core::HRESULT(0x80004005u32 as i32), e.to_string())
        })?;
    let process = GetCurrentProcess();
    let exception_info = MINIDUMP_EXCEPTION_INFORMATION {
        ThreadId: windows::Win32::System::Threading::GetCurrentThreadId(),
        ExceptionPointers: exception as *mut _,
        ClientPointers: false.into(),
    };
    let dump_type = MINIDUMP_TYPE(
        MiniDumpNormal.0 | MiniDumpWithIndirectlyReferencedMemory.0 | MiniDumpWithThreadInfo.0,
    );
    MiniDumpWriteDump(
        process,
        GetCurrentProcessId(),
        windows::Win32::Foundation::HANDLE(file.as_raw_handle() as *mut _),
        dump_type,
        Some(&exception_info),
        None,
        None,
    )?;
    Ok(())
}

fn prepare_crash_dir() -> PathBuf {
    let dir = PathBuf::from("logs").join("crash-reports");
    if file_io_policy::writes_allowed() {
        let _ = fs::create_dir_all(&dir);
    }
    dir
}

fn write_report(path: &PathBuf, text: &str) {
    if !file_io_policy::writes_allowed() {
        return;
    }

    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    {
        let _ = file.write_all(text.as_bytes());
        let _ = file.flush();
    }
}

unsafe fn exception_flags(exception: *const EXCEPTION_POINTERS) -> u32 {
    if exception.is_null() || (*exception).ExceptionRecord.is_null() {
        return 0;
    }
    (*(*exception).ExceptionRecord).ExceptionFlags
}

unsafe fn exception_parameters(exception: *const EXCEPTION_POINTERS) -> String {
    if exception.is_null() || (*exception).ExceptionRecord.is_null() {
        return "<unavailable>".to_string();
    }
    let record = &*(*exception).ExceptionRecord;
    let count = (record.NumberParameters as usize).min(record.ExceptionInformation.len());
    let raw = record.ExceptionInformation[..count]
        .iter()
        .enumerate()
        .map(|(index, value)| format!("param[{index}]=0x{value:X}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    if record.ExceptionCode.0 as u32 == 0xC0000005 && count >= 2 {
        let operation = match record.ExceptionInformation[0] {
            0 => "read",
            1 => "write",
            8 => "execute",
            _ => "unknown",
        };
        format!(
            "access_violation.operation={}\r\naccess_violation.target=0x{:X}\r\n{}",
            operation,
            record.ExceptionInformation[1],
            if raw.is_empty() { "<none>" } else { &raw }
        )
    } else if raw.is_empty() {
        "<none>".to_string()
    } else {
        raw
    }
}

unsafe fn exception_code(exception: *const EXCEPTION_POINTERS) -> u32 {
    if exception.is_null() || (*exception).ExceptionRecord.is_null() {
        return 0;
    }
    (*(*exception).ExceptionRecord).ExceptionCode.0 as u32
}

unsafe fn exception_address(exception: *const EXCEPTION_POINTERS) -> usize {
    if exception.is_null() || (*exception).ExceptionRecord.is_null() {
        return 0;
    }
    (*(*exception).ExceptionRecord).ExceptionAddress as usize
}

fn module_path_from_address(address: usize) -> String {
    if address == 0 {
        return "<unknown>".to_string();
    }

    unsafe {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        if VirtualQuery(
            Some(address as *const _),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        ) == 0
        {
            return "<unknown>".to_string();
        }

        let module = HMODULE(mbi.AllocationBase);
        if module.is_invalid() {
            return "<unknown>".to_string();
        }

        let mut buffer = vec![0u16; 1024];
        let len = GetModuleFileNameW(Some(module), &mut buffer) as usize;
        if len == 0 {
            return format!("0x{:X}", module.0 as usize);
        }

        String::from_utf16_lossy(&buffer[..len])
    }
}

fn raw_address_description(address: usize) -> String {
    if address == 0 {
        return "0x0 <unknown>".to_string();
    }
    unsafe {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        if VirtualQuery(
            Some(address as *const _),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        ) == 0
        {
            return format!("0x{address:X} <VirtualQuery-failed>");
        }
        let base = mbi.AllocationBase as usize;
        let path = module_path_from_address(address);
        format!("0x{address:X} {}+0x{:X}", path, address.saturating_sub(base))
    }
}

/// Collects the faulting thread's return-address chain from the exception
/// context. Falls back to the live stack (the filter runs on the faulting
/// thread) when the context is unusable or the walker cannot start. Under an
/// active native Mod/preload loader-lock scope only frame #0 is collected:
/// DbgHelp can deadlock on the loader lock, so full unwinding is left to the
/// generated minidump.
fn exception_frame_addresses(
    exception: *const EXCEPTION_POINTERS,
    loader_lock_sensitive: bool,
) -> Vec<usize> {
    unsafe {
        if exception.is_null() || (*exception).ContextRecord.is_null() {
            return capture_current_frames();
        }
        let source = &*(*exception).ContextRecord;
        #[cfg(target_arch = "x86_64")]
        let (pc, fp, sp) = (source.Rip, source.Rbp, source.Rsp);
        #[cfg(target_arch = "aarch64")]
        let (pc, fp, sp) = (source.Pc, source.Anonymous.X[29], source.Sp);
        if loader_lock_sensitive {
            return vec![pc as usize];
        }

        let process = GetCurrentProcess();
        let thread = GetCurrentThread();
        // The Windows ARM64 CONTEXT ABI has a 16-byte alignment requirement.
        #[repr(align(16))]
        struct AlignedContext(windows::Win32::System::Diagnostics::Debug::CONTEXT);
        let mut context = AlignedContext(*source);
        let mut frame = STACKFRAME64 {
            AddrPC: ADDRESS64 {
                Offset: pc,
                Segment: 0,
                Mode: AddrModeFlat,
            },
            AddrReturn: ADDRESS64::default(),
            AddrFrame: ADDRESS64 {
                Offset: fp,
                Segment: 0,
                Mode: AddrModeFlat,
            },
            AddrStack: ADDRESS64 {
                Offset: sp,
                Segment: 0,
                Mode: AddrModeFlat,
            },
            AddrBStore: ADDRESS64::default(),
            FuncTableEntry: std::ptr::null_mut(),
            Params: [0; 4],
            Far: false.into(),
            Virtual: false.into(),
            Reserved: [0; 3],
            KdHelp: KDHELP64::default(),
        };

        let mut frames = Vec::new();
        for _ in 0..62 {
            let result = StackWalk64(
                IMAGE_FILE_MACHINE_NATIVE.0 as u32,
                process,
                thread,
                &mut frame,
                &mut context.0 as *mut _ as *mut _,
                None,
                Some(stackwalk_function_table_access),
                Some(stackwalk_get_module_base),
                None,
            );
            if !result.as_bool() || frame.AddrPC.Offset == 0 {
                break;
            }
            frames.push(frame.AddrPC.Offset as usize);
        }
        if frames.is_empty() {
            capture_current_frames()
        } else {
            frames
        }
    }

}

fn capture_current_frames() -> Vec<usize> {
    unsafe {
        let mut frames: [*mut core::ffi::c_void; 62] = [std::ptr::null_mut(); 62];
        let captured = RtlCaptureStackBackTrace(0, &mut frames, None);
        (0..captured as usize)
            .map(|index| frames[index] as usize)
            .collect()
    }
}

fn format_stack_frames(frames: &[usize], loader_lock_sensitive: bool) -> String {
    if frames.is_empty() {
        return "<empty>".to_string();
    }
    frames
        .iter()
        .enumerate()
        .map(|(index, address)| {
            let description = if loader_lock_sensitive {
                raw_address_description(*address)
            } else {
                symbolize_address(*address)
            };
            format!("#{index} {description}")
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Full module snapshot at crash time (base, size, path, sorted by base) so
/// any address from the stack or registers can be mapped to its owning binary
/// after the fact.
fn loaded_modules_text() -> String {
    unsafe {
        let process = GetCurrentProcess();
        let mut needed = 0u32;
        if EnumProcessModules(process, std::ptr::null_mut(), 0, &mut needed).is_err() || needed == 0 {
            return "<unavailable>".to_string();
        }
        let count = (needed / std::mem::size_of::<HMODULE>() as u32) as usize;
        let mut modules = vec![HMODULE::default(); count];
        let mut written = 0u32;
        if EnumProcessModules(
            process,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<HMODULE>()) as u32,
            &mut written,
        )
        .is_err()
        {
            return "<unavailable>".to_string();
        }
        let loaded = (written as usize / std::mem::size_of::<HMODULE>()).min(count);

        let mut lines: Vec<(usize, String)> = Vec::with_capacity(loaded);
        for module in &modules[..loaded] {
            let mut info = MODULEINFO::default();
            if GetModuleInformation(process, *module, &mut info, std::mem::size_of::<MODULEINFO>() as u32)
                .is_err()
            {
                continue;
            }
            let mut buffer = vec![0u16; 1024];
            let len = GetModuleFileNameW(Some(*module), &mut buffer) as usize;
            let path = if len == 0 {
                "<unknown>".to_string()
            } else {
                String::from_utf16_lossy(&buffer[..len])
            };
            let base = info.lpBaseOfDll as usize;
            lines.push((base, format!("0x{base:016X} size=0x{:X} {}", info.SizeOfImage, path)));
        }
        if lines.is_empty() {
            return "<unavailable>".to_string();
        }
        lines.sort_by(|left, right| left.0.cmp(&right.0));
        lines.into_iter().map(|(_, line)| line).collect::<Vec<_>>().join("\r\n")
    }
}

fn current_stack_trace() -> String {
    format_stack_frames(&capture_current_frames(), false)
}

fn register_dump(exception: *const EXCEPTION_POINTERS) -> String {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        if exception.is_null() || (*exception).ContextRecord.is_null() {
            return "<unavailable>".to_string();
        }

        let ctx = &*(*exception).ContextRecord;
        return format!(
            "rip=0x{:X}\r\nrsp=0x{:X}\r\nrbp=0x{:X}\r\nrax=0x{:X}\r\nrbx=0x{:X}\r\nrcx=0x{:X}\r\nrdx=0x{:X}\r\nrsi=0x{:X}\r\nrdi=0x{:X}\r\nr8=0x{:X}\r\nr9=0x{:X}\r\nr10=0x{:X}\r\nr11=0x{:X}\r\nr12=0x{:X}\r\nr13=0x{:X}\r\nr14=0x{:X}\r\nr15=0x{:X}",
            ctx.Rip,
            ctx.Rsp,
            ctx.Rbp,
            ctx.Rax,
            ctx.Rbx,
            ctx.Rcx,
            ctx.Rdx,
            ctx.Rsi,
            ctx.Rdi,
            ctx.R8,
            ctx.R9,
            ctx.R10,
            ctx.R11,
            ctx.R12,
            ctx.R13,
            ctx.R14,
            ctx.R15,
        );
    }

    #[cfg(target_arch = "aarch64")]
    unsafe {
        if exception.is_null() || (*exception).ContextRecord.is_null() {
            return "<unavailable>".to_string();
        }
        let ctx = &*(*exception).ContextRecord;
        let mut result = format!("pc=0x{:X}\r\nsp=0x{:X}\r\ncpsr=0x{:X}", ctx.Pc, ctx.Sp, ctx.Cpsr);
        for (index, register) in ctx.Anonymous.X.iter().enumerate() {
            let _ = write!(result, "\r\nx{index}=0x{register:X}");
        }
        result
    }
}

fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return "<null>".to_string();
    }

    unsafe {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(slice::from_raw_parts(ptr, len))
    }
}

fn external_logger_path(module_handle: usize) -> Option<PathBuf> {
    if module_handle == 0 {
        return None;
    }

    unsafe {
        let mut buffer = vec![0u16; 1024];
        let len = GetModuleFileNameW(Some(HMODULE(module_handle as *mut _)), &mut buffer) as usize;
        if len == 0 {
            return None;
        }
        let module_path = PathBuf::from(String::from_utf16_lossy(&buffer[..len]));
        let module_dir = module_path.parent()?;
        let logger_path = module_dir.join("BLoaderCrashLogger.exe");
        (crate::platform::utils::pe_machine(&logger_path) == Some(IMAGE_FILE_MACHINE_NATIVE.0))
            .then_some(logger_path)
    }
}

fn module_base_from_address(address: usize) -> Option<usize> {
    if address == 0 {
        return None;
    }
    unsafe {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        if VirtualQuery(
            Some(address as *const _),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        ) == 0
        {
            return None;
        }
        let module = HMODULE(mbi.AllocationBase);
        if module.is_invalid() {
            return None;
        }
        Some(module.0 as usize)
    }
}

fn symbolize_address(address: usize) -> String {
    let module = module_path_from_address(address);
    let mut line = if let Some(base) = module_base_from_address(address) {
        format!("0x{address:X} {module}+0x{:X}", address.saturating_sub(base))
    } else {
        format!("0x{address:X} {module}")
    };

    // Without PDB/symbols the module+offset above is still valid evidence.
    if address == 0 || !ensure_symbols_initialized() {
        return line;
    }

    if let Some(symbol) = symbol_name_from_address(address) {
        line.push_str(&format!(" | {symbol}"));
    }

    if let Some(source) = source_line_from_address(address) {
        line.push_str(&format!(" | {source}"));
    }

    line
}

fn ensure_symbols_initialized() -> bool {
    *SYMBOLS_READY.get_or_init(|| unsafe {
        let process = GetCurrentProcess();
        let _ = SymSetOptions(SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES | SYMOPT_UNDNAME);
        SymInitializeW(process, PCWSTR::null(), true).is_ok()
    })
}

fn symbol_name_from_address(address: usize) -> Option<String> {
    let process = unsafe { GetCurrentProcess() };
    crate::platform::symbol_buffer::symbol_name_from_address(process, address)
}

fn source_line_from_address(address: usize) -> Option<String> {
    unsafe {
        let process = GetCurrentProcess();
        let mut displacement = 0u32;
        let mut line = IMAGEHLP_LINEW64::default();
        line.SizeOfStruct = std::mem::size_of::<IMAGEHLP_LINEW64>() as u32;

        SymGetLineFromAddrW64(process, address as u64, &mut displacement, &mut line).ok()?;

        let file = pwstr_to_string(line.FileName);
        Some(format!(
            "{}:{} +0x{:X}",
            file, line.LineNumber, displacement
        ))
    }
}

fn pwstr_to_string(ptr: windows::core::PWSTR) -> String {
    let raw = ptr.0;
    if raw.is_null() {
        return "<unknown>".to_string();
    }

    unsafe {
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(slice::from_raw_parts(raw, len))
    }
}

#[cfg(test)]
mod passive_witness_tests {
    use super::*;

    #[test]
    fn safe_filename_keeps_ascii_and_replaces_one_character_at_a_time() {
        assert_eq!(sanitize_file_component("mod-Name_2.0"), "mod-Name_2.0");
        assert_eq!(sanitize_file_component(""), "unknown");
        assert_eq!(sanitize_file_component("模😀/a"), "___a");
    }

    #[test]
    fn only_tracked_fatal_exceptions_are_witnessed() {
        assert!(is_tracked_fatal_exception(0xC0000005));
        assert!(is_tracked_fatal_exception(0xC0000409));
        assert!(is_tracked_fatal_exception(0xC00000FD));
        assert!(!is_tracked_fatal_exception(0x80000003));
        assert!(!is_tracked_fatal_exception(0xE06D7363));
        assert!(!is_tracked_fatal_exception(0));
    }

    #[test]
    fn fixed_witness_record_never_allocates_or_overruns() {
        let mut record = FixedExceptionLine { data: [0; 512], len: 0 };
        assert!(write!(&mut record, "code=0x{:08X} fault=0x{:X}", 0xC0000005u32, 0x1234u64).is_ok());
        assert_eq!(std::str::from_utf8(&record.data[..record.len]).unwrap(), "code=0xC0000005 fault=0x1234");
        assert!(record.write_str(&"x".repeat(513)).is_err());
        assert!(record.len < record.data.len());
    }
}
