// External crash logger for BLoader.
//
// Runs as a separate process, attaches to the game process as a debugger and
// records every second-chance exception (including 0xC0000409 fast-fail, which
// bypasses in-process VEH/SEH handlers) as a minidump plus symbolicated text
// and JSON reports. First-chance fatal exceptions are logged with a stack so
// cross-DLL access violations can be located even when something handles them.
#[path = "../../../src/platform/symbol_buffer.rs"]
mod symbol_buffer;

use std::collections::HashSet;
use std::env;
use std::ffi::CStr;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use winreg::RegKey;
use winreg::enums::*;

use chrono::{Local, Utc};
use windows::Win32::Foundation::{
    CloseHandle, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED, EXCEPTION_BREAKPOINT, HANDLE, HMODULE,
};
use windows::Win32::System::Diagnostics::Debug::{
    AddrModeFlat, ADDRESS64, CONTEXT, CREATE_PROCESS_DEBUG_EVENT,
    CREATE_THREAD_DEBUG_EVENT, ContinueDebugEvent, DEBUG_EVENT, DebugActiveProcess,
    DebugActiveProcessStop, EXCEPTION_DEBUG_EVENT, EXCEPTION_POINTERS, EXCEPTION_RECORD,
    EXIT_PROCESS_DEBUG_EVENT, GetThreadContext, IMAGEHLP_LINEW64, LOAD_DLL_DEBUG_EVENT,
    MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE, MiniDumpNormal,
    MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules,
    MiniDumpWriteDump, STACKFRAME64, SYMOPT_DEFERRED_LOADS,
    SYMOPT_LOAD_LINES, SYMOPT_UNDNAME, StackWalk64, SymCleanup,
    SymFunctionTableAccess64, SymGetLineFromAddrW64, SymGetModuleBase64, SymInitializeW,
    SymRefreshModuleList, SymSetOptions, WaitForDebugEvent,
};
use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQueryEx};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModules, GetModuleInformation, K32GetModuleFileNameExW,
    K32GetProcessImageFileNameW, MODULEINFO,
};
#[cfg(target_arch = "x86_64")]
use windows::Win32::System::{
    Diagnostics::Debug::CONTEXT_ALL_AMD64 as CONTEXT_ALL_NATIVE,
    SystemInformation::IMAGE_FILE_MACHINE_AMD64 as IMAGE_FILE_MACHINE_NATIVE,
};
#[cfg(target_arch = "aarch64")]
use windows::Win32::System::{
    Diagnostics::Debug::CONTEXT_ALL_ARM64 as CONTEXT_ALL_NATIVE,
    SystemInformation::IMAGE_FILE_MACHINE_ARM64 as IMAGE_FILE_MACHINE_NATIVE,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenThread, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
};
use windows::core::{PCSTR, PCWSTR};

// Windows' native CONTEXT requires 16-byte alignment, including ARM64.
#[repr(align(16))]
struct AlignedContext(CONTEXT);

impl std::ops::Deref for AlignedContext {
    type Target = CONTEXT;
    fn deref(&self) -> &CONTEXT { &self.0 }
}

impl std::ops::DerefMut for AlignedContext {
    fn deref_mut(&mut self) -> &mut CONTEXT { &mut self.0 }
}

const MAX_FIRST_CHANCE_ENTRIES: u32 = 64;

fn main() {
    let args = Args::parse();
    if args.pid == 0 {
        let message = "missing --pid";
        write_startup_error(&args.out_dir, message);
        std::process::exit(2);
    }
    let out_dir = args.out_dir.clone();
    if let Err(error) = run(args) {
        write_startup_error(&out_dir, &error);
    }
}

struct Args {
    pid: u32,
    out_dir: PathBuf,
    loader_version: String,
    game_version: String,
    notific_bmcbl: bool,
}

impl Args {
    fn parse() -> Self {
        let mut pid = 0u32;
        let mut out_dir = PathBuf::from("logs").join("crash-reports");
        let mut loader_version = "unknown".to_string();
        let mut game_version = "unknown".to_string();
        let mut notific_bmcbl = true;
        let mut iter = env::args().skip(1);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--pid" => {
                    if let Some(value) = iter.next() {
                        pid = value.parse().unwrap_or(0);
                    }
                }
                "--out" => {
                    if let Some(value) = iter.next() {
                        out_dir = PathBuf::from(value);
                    }
                }
                "--loader-version" => {
                    if let Some(value) = iter.next() {
                        loader_version = value;
                    }
                }
                "--game-version" => {
                    if let Some(value) = iter.next() {
                        game_version = value;
                    }
                }
                "--no-notify" => {
                    notific_bmcbl = false;
                }
                _ => {}
            }
        }
        Self {
            pid,
            out_dir,
            loader_version,
            game_version,
            notific_bmcbl,
        }
    }
}

struct SessionLog {
    file: Option<fs::File>,
}

impl SessionLog {
    fn open(out_dir: &Path) -> Self {
        let path = out_dir.join(format!(
            "crash-logger-session-{}.log",
            Local::now().format("%Y%m%d-%H%M%S-%3f")
        ));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .ok();
        Self { file }
    }

    fn line(&mut self, text: &str) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let _ = writeln!(
            file,
            "[{}] {}",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            text
        );
        let _ = file.flush();
    }
}

/// Persistent handle to the debugged process plus one-time DbgHelp setup.
struct Target {
    pid: u32,
    process: HANDLE,
    symbols_ready: bool,
    game_version: String,
    first_chance_log: Option<PathBuf>,
}

impl Target {
    unsafe fn open(pid: u32, game_version: String) -> Result<Self, String> {
        let process = unsafe {
            OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid)
                .map_err(|error| format!("OpenProcess failed: {error}"))?
        };
        if let Err(error) = verify_target_architecture(process) {
            close_handle(process);
            return Err(error);
        }
        Ok(Self {
            pid,
            process,
            symbols_ready: false,
            game_version,
            first_chance_log: None,
        })
    }

    fn ensure_symbols(&mut self) -> bool {
        if self.symbols_ready {
            let _ = unsafe { SymRefreshModuleList(self.process) };
            return true;
        }
        let initialized = unsafe {
            let _ = SymSetOptions(SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES | SYMOPT_UNDNAME);
            SymInitializeW(self.process, PCWSTR::null(), true).is_ok()
        };
        if initialized {
            self.symbols_ready = true;
        }
        initialized
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        unsafe {
            if self.symbols_ready {
                let _ = SymCleanup(self.process);
            }
        }
        close_handle(self.process);
    }
}


/// Do not pass a context of another architecture to GetThreadContext or DbgHelp.
fn verify_target_architecture(process: HANDLE) -> Result<(), String> {
    type QueryMachine = unsafe extern "system" fn(HANDLE, *mut u16, *mut u16) -> i32;
    let query = unsafe {
        GetModuleHandleW(windows::core::w!("kernel32.dll")).ok()
            .and_then(|module| GetProcAddress(module, PCSTR(b"IsWow64Process2\0".as_ptr())))
            .map(|procedure| std::mem::transmute::<_, QueryMachine>(procedure))
    };
    let mut guest = 0u16;
    let mut host = 0u16;
    if let Some(query) = query
        && unsafe { query(process, &mut guest, &mut host) } != 0
    {
        let machine = if guest == 0 { host } else { guest };
        if machine != IMAGE_FILE_MACHINE_NATIVE.0 {
            return Err(format!("Target process machine 0x{machine:04X} does not match this crash logger"));
        }
        if host == 0xAA64 {
            // Windows can report an ARM64EC process as x64. Read the executable
            // identity as well; refuse unsupported hybrid PE images.
            let mut path = vec![0u16; 32768];
            let len = unsafe { K32GetModuleFileNameExW(Some(process), None, &mut path) } as usize;
            if len == 0 || len >= path.len() {
                return Err("Cannot verify executable machine of Windows-on-ARM target".into());
            }
            use std::os::windows::ffi::OsStringExt;
            let path = PathBuf::from(std::ffi::OsString::from_wide(&path[..len]));
            if executable_machine(&path) != Some(IMAGE_FILE_MACHINE_NATIVE.0) {
                return Err("Target PE machine is unknown, hybrid, or incompatible".into());
            }
        }
        return Ok(());
    }
    // Retain the existing Wine/x64 fallback on older compatible API surfaces.
    #[cfg(target_arch = "x86_64")]
    if query.is_none() || is_wine_process() {
        return Ok(());
    }
    Err("Cannot verify target process architecture; refusing debug attach".into())
}

fn executable_machine(path: &Path) -> Option<u16> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).ok()?;
    if &dos[..2] != b"MZ" { return None; }
    let offset = u32::from_le_bytes(dos[60..64].try_into().ok()?) as u64;
    if offset < 64 || offset.checked_add(6)? > file.metadata().ok()?.len() { return None; }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut header = [0u8; 6];
    file.read_exact(&mut header).ok()?;
    (&header[..4] == b"PE\0\0").then(|| u16::from_le_bytes([header[4], header[5]]))
}

fn close_handle(handle: HANDLE) {
    if !handle.0.is_null() && handle.0 as isize != -1 {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    if args.pid == 0 {
        return Err("missing --pid".to_string());
    }
    fs::create_dir_all(&args.out_dir).map_err(|e| e.to_string())?;
    let mut session = SessionLog::open(&args.out_dir);
    session.line(&format!(
        "started debugger pid={} out={} loader_version={}",
        args.pid,
        args.out_dir.display(),
        args.loader_version
    ));

    unsafe {
        DebugActiveProcess(args.pid)
            .map_err(|error| format!("DebugActiveProcess failed: {error}"))?;
    }
    session.line("debugger attached");

    let result = (|| -> Result<(), String> {
        let mut target = unsafe { Target::open(args.pid, args.game_version.clone())? };
        let mut state = LoggerState::default();
        state.bmcbl_notify_enabled = args.notific_bmcbl;
        debug_loop(
            &mut target,
            &args.out_dir,
            &args.loader_version,
            &mut state,
            &mut session,
        )
    })();

    unsafe {
        let _ = DebugActiveProcessStop(args.pid);
    }
    session.line(&format!(
        "debugger detached result={}",
        result.as_ref().err().cloned().unwrap_or_else(|| "ok".to_string())
    ));
    result
}

#[derive(Default)]
struct LoggerState {
    first_chance_seen: HashSet<(u32, usize, u32)>,
    first_chance_entries: u32,
    first_chance_suppressed: bool,
    second_chance_captures: u32,
    bmcbl_notified: bool,
    bmcbl_notify_enabled: bool,
}

fn debug_loop(
    target: &mut Target,
    out_dir: &Path,
    loader_version: &str,
    state: &mut LoggerState,
    session: &mut SessionLog,
) -> Result<(), String> {
    loop {
        let mut event = DEBUG_EVENT::default();
        unsafe {
            WaitForDebugEvent(&mut event, u32::MAX)
                .map_err(|e| format!("WaitForDebugEvent failed: {e}"))?;
        }

        let mut continue_status = DBG_CONTINUE;
        match event.dwDebugEventCode {
            EXCEPTION_DEBUG_EVENT => {
                let info = unsafe { event.u.Exception };
                let code = info.ExceptionRecord.ExceptionCode.0 as u32;
                let first_chance = info.dwFirstChance != 0;
                if (code == EXCEPTION_BREAKPOINT.0 as u32 || code == 0x8000_0004) && first_chance {
                    // Initial attach breakpoint and any debugger single-step.
                    continue_status = DBG_CONTINUE;
                } else if first_chance {
                    if is_tracked_exception(code) {
                        record_first_chance(
                            target,
                            event.dwThreadId,
                            &info.ExceptionRecord,
                            out_dir,
                            state,
                            session,
                        );
                    }
                    // Let the game's own exception handlers see first-chance
                    // exceptions. This logger only observes.
                    continue_status = DBG_EXCEPTION_NOT_HANDLED;
                } else {
                    state.second_chance_captures += 1;
                    let result = capture_second_chance(
                        target,
                        event.dwThreadId,
                        &info.ExceptionRecord,
                        out_dir,
                        loader_version,
                    );
                    match &result {
                        Ok(report) => {
                            session.line(&format!(
                                "second_chance captured pid={} thread={} code=0x{code:08X} report={}",
                                target.pid,
                                event.dwThreadId,
                                report.display()
                            ));
                            if state.bmcbl_notify_enabled && !state.bmcbl_notified {
                                state.bmcbl_notified = true;
                                notify_bmcbl_crash_window(session);
                            }
                        }
                        Err(error) => session.line(&format!(
                            "second_chance capture failed pid={} thread={} code=0x{code:08X} error={error}",
                            target.pid, event.dwThreadId
                        )),
                    }
                    continue_status = DBG_EXCEPTION_NOT_HANDLED;
                }
            }
            CREATE_PROCESS_DEBUG_EVENT => {
                let info = unsafe { &event.u.CreateProcessInfo };
                close_handle(info.hFile);
                close_handle(info.hProcess);
                close_handle(info.hThread);
            }
            CREATE_THREAD_DEBUG_EVENT => {
                let info = unsafe { &event.u.CreateThread };
                close_handle(info.hThread);
            }
            LOAD_DLL_DEBUG_EVENT => {
                let info = unsafe { &event.u.LoadDll };
                close_handle(info.hFile);
            }
            EXIT_PROCESS_DEBUG_EVENT => {
                let exit_code = unsafe { event.u.ExitProcess.dwExitCode };
                session.line(&format!("target exited exit_code=0x{exit_code:08X}"));
                unsafe {
                    ContinueDebugEvent(event.dwProcessId, event.dwThreadId, continue_status)
                        .map_err(|e| format!("ContinueDebugEvent failed: {e}"))?;
                }
                break;
            }
            _ => {}
        }

        unsafe {
            ContinueDebugEvent(event.dwProcessId, event.dwThreadId, continue_status)
                .map_err(|e| format!("ContinueDebugEvent failed: {e}"))?;
        }
    }

    Ok(())
}

fn is_tracked_exception(code: u32) -> bool {
    matches!(
        code,
        0xC000_0005 // STATUS_ACCESS_VIOLATION
            | 0xC000_0006 // STATUS_IN_PAGE_ERROR
            | 0xC000_0017 // STATUS_NO_MEMORY
            | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
            | 0xC000_0025 // STATUS_NONCONTINUABLE_EXCEPTION
            | 0xC000_007B // STATUS_INVALID_IMAGE_FORMAT
            | 0xC000_0094 // STATUS_INTEGER_DIVIDE_BY_ZERO
            | 0xC000_0096 // STATUS_PRIVILEGED_INSTRUCTION
            | 0xC000_00FD // STATUS_STACK_OVERFLOW
            | 0xC000_0135 // STATUS_DLL_NOT_FOUND
            | 0xC000_0139 // STATUS_ENTRYPOINT_NOT_FOUND
            | 0xC000_0142 // STATUS_DLL_INIT_FAILED
            | 0xC000_0374 // STATUS_HEAP_CORRUPTION
            | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN / fast-fail
            | 0xC000_041D // STATUS_ASSERTION_FAILURE
            | 0xC000_0602 // STATUS_FAIL_FAST_EXCEPTION
            | 0x4000_0015 // STATUS_FATAL_APP_EXIT
    )
}

fn record_first_chance(
    target: &mut Target,
    thread_id: u32,
    record: &EXCEPTION_RECORD,
    out_dir: &Path,
    state: &mut LoggerState,
    session: &mut SessionLog,
) {
    let code = record.ExceptionCode.0 as u32;
    let address = record.ExceptionAddress as usize;
    if !state.first_chance_seen.insert((code, address, thread_id)) {
        return;
    }
    let log_path = if let Some(path) = target.first_chance_log.as_ref() {
        path.clone()
    } else {
        let path = out_dir.join(format!(
            "crash-first-chance-{}.log",
            Local::now().format("%Y%m%d-%H%M%S-%3f")
        ));
        target.first_chance_log = Some(path.clone());
        path
    };
    if state.first_chance_entries >= MAX_FIRST_CHANCE_ENTRIES {
        if !state.first_chance_suppressed {
            state.first_chance_suppressed = true;
            let line = format!(
                "[{}] first_chance_suppressed code=0x{code:08X} address=0x{address:X} reason=entry-limit\n",
                Local::now().to_rfc3339()
            );
            append_report(&log_path, &line);
            session.line(&format!(
                "first_chance_suppressed after {} entries",
                state.first_chance_entries
            ));
        }
        return;
    }
    state.first_chance_entries += 1;

    let mut text = String::new();
    let _ = writeln!(
        text,
        "[{}] first_chance tid={} code=0x{code:08X} flags=0x{:08X} address=0x{address:X}",
        Local::now().to_rfc3339(),
        thread_id,
        record.ExceptionFlags
    );
    let module = module_path_from_address(target.process, address);
    let symbol = symbolize_address(target, address);
    let _ = writeln!(text, "  module={module}");
    let _ = writeln!(text, "  symbol={symbol}");
    let parameters = exception_parameters(record);
    for line in parameters.lines().take(16) {
        let _ = writeln!(text, "  param={line}");
    }

    let thread = unsafe {
        OpenThread(
            THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
            false,
            thread_id,
        )
    };
    match thread {
        Ok(thread) => {
            let mut context = AlignedContext(CONTEXT::default());
            context.ContextFlags = CONTEXT_ALL_NATIVE;
            if unsafe { GetThreadContext(thread, &mut context.0) }.is_ok() {
                text.push_str(&format_stack(&stack_trace(target, thread, &context), 2));
            } else {
                text.push_str("  stack=<GetThreadContext failed>\n");
            }
            close_handle(thread);
        }
        Err(error) => {
            let _ = writeln!(text, "  stack=<OpenThread failed: {error}>");
        }
    }
    append_report(&log_path, &text);
    session.line(&format!(
        "first_chance tid={thread_id} code=0x{code:08X} address=0x{address:X} module={module}"
    ));
}

fn capture_second_chance(
    target: &mut Target,
    thread_id: u32,
    record: &EXCEPTION_RECORD,
    out_dir: &Path,
    loader_version: &str,
) -> Result<PathBuf, String> {
    let thread = unsafe {
        OpenThread(
            THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
            false,
            thread_id,
        )
        .map_err(|error| format!("OpenThread failed: {error}"))?
    };
    let result = capture_second_chance_inner(target, thread_id, thread, record, out_dir, loader_version);
    close_handle(thread);
    result
}

fn capture_second_chance_inner(
    target: &mut Target,
    thread_id: u32,
    thread: HANDLE,
    record: &EXCEPTION_RECORD,
    out_dir: &Path,
    loader_version: &str,
) -> Result<PathBuf, String> {
    let mut context = AlignedContext(CONTEXT::default());
    context.ContextFlags = CONTEXT_ALL_NATIVE;
    unsafe {
        GetThreadContext(thread, &mut context.0)
            .map_err(|error| format!("GetThreadContext failed: {error}"))?;
    }

    let now = Local::now();
    let timestamp = now.format("%Y%m%d-%H%M%S-%3f").to_string();
    let rfc3339 = now.to_rfc3339();
    let exception_code = record.ExceptionCode.0 as u32;
    let report_path =
        out_dir.join(format!("crash-debugger-{exception_code:08X}-{timestamp}.txt"));
    let json_path =
        out_dir.join(format!("crash-debugger-{exception_code:08X}-{timestamp}.json"));
    let dump_path =
        out_dir.join(format!("crash-debugger-{exception_code:08X}-{timestamp}.dmp"));

    let exception_flags = record.ExceptionFlags;
    let exception_address = record.ExceptionAddress as usize;
    let exception_module = redact_line_user_path(&module_path_from_address(target.process, exception_address));
    let exception_symbol = redact_line_user_path(&symbolize_address(target, exception_address));
    let parameters = exception_parameters(record);
    let loaded_modules = redact_text_user_paths(&loaded_modules_text(target.process));
    let registers = register_dump(&context);
    let stack = redact_text_user_paths(&stack_trace(target, thread, &context));
    let (suspect_mods, mod_stack_frame) = suspect_mod_frames(&stack);
    let fault_in_mods = is_mod_module_path(&exception_module);
    let owner_type = if fault_in_mods {
        "mod"
    } else if !suspect_mods.is_empty() {
        "mod-in-stack"
    } else if exception_module.to_ascii_lowercase().contains("bloader") {
        "loader"
    } else {
        "unresolved"
    };
    let reason = if fault_in_mods {
        "faulting instruction belongs to a module under a mods directory"
    } else if !suspect_mods.is_empty() {
        "faulting module is outside mods but a mod DLL frame is on the crash stack"
    } else {
        "second-chance exception captured by external debugger; no mod frame matched"
    };
    let suspect_mods_text = suspect_mods.join(", ");
    let mut suspect_mods_json = String::new();
    for (index, name) in suspect_mods.iter().enumerate() {
        if index > 0 {
            suspect_mods_json.push_str(", ");
        }
        suspect_mods_json.push_str(&json_escape(name));
    }
    let mod_stack_frame_json = match mod_stack_frame {
        Some(index) => index.to_string(),
        None => "null".to_string(),
    };
    let attribution_text = format!(
        "owner_type={owner_type}\r\nsuspect_mods={suspect_mods_text}\r\nmod_stack_frame={mod_stack_frame_json}\r\nreason={reason}"
    );
    let environment = collect_environment(target);

    let dump_result = write_minidump(
        &dump_path,
        target.pid,
        target.process,
        thread_id,
        record,
        &context,
    );
    let (dump_ok, dump_error) = match &dump_result {
        Ok(()) => (true, String::new()),
        Err(error) => (false, error.clone()),
    };

    let text = format!(
        "timestamp={}\r\nloader_version={}\r\nloader_profile=external-debugger\r\nphase=debugger\r\nprocess_id={}\r\nthread_id={}\r\nexception_code=0x{exception_code:08X}\r\nexception_flags=0x{exception_flags:08X}\r\nexception_address=0x{exception_address:X}\r\nexception_module={}\r\nexception_symbol={}\r\nreport={}\r\njson={}\r\ndump={}\r\ndump_ok={}\r\n\r\n[environment]\r\n{}\r\n\r\n[attribution]\r\n{}\r\n\r\n[exception_parameters]\r\n{}\r\n\r\n[loaded_modules]\r\n{}\r\n\r\n[registers]\r\n{}\r\n\r\n[stack]\r\n{}\r\n",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        loader_version,
        target.pid,
        thread_id,
        exception_module,
        exception_symbol,
        report_path.display(),
        json_path.display(),
        dump_path.display(),
        dump_ok,
        environment.text,
        attribution_text,
        parameters,
        loaded_modules,
        registers,
        stack,
    );
    write_report(&report_path, &text)?;

    let json = format!(
        "{{\n  \"timestamp\": {},\n  \"loader_version\": {},\n  \"loader_profile\": \"external-debugger\",\n  \"phase\": \"debugger\",\n  \"process_id\": {},\n  \"thread_id\": {},\n  \"exception_code\": \"0x{exception_code:08X}\",\n  \"exception_flags\": \"0x{exception_flags:08X}\",\n  \"exception_address\": \"0x{exception_address:X}\",\n  \"exception_module\": {},\n  \"fault_module\": {},\n  \"exception_symbol\": {},\n  \"exception_parameters\": {},\n  \"environment\": {},\n  \"attribution\": {{\n    \"owner_type\": {},\n    \"mod_id\": null,\n    \"mod_name\": null,\n    \"mod_version\": null,\n    \"mod_kind\": null,\n    \"mod_path\": null,\n    \"active_phase\": \"external-debugger\",\n    \"confidence\": {},\n    \"reason\": {},\n    \"suspect_mods\": [{}],\n    \"mod_stack_frame\": {}\n  }},\n  \"active_context\": \"\",\n  \"active_stdio\": \"\",\n  \"mod_inventory\": \"\",\n  \"recent_mod_events\": \"\",\n  \"loaded_modules\": {},\n  \"registers\": {},\n  \"stack\": {},\n  \"text_report\": {},\n  \"minidump\": {},\n  \"dump_ok\": {},\n  \"dump_error\": {},\n  \"first_chance_entries\": 0\n}}\n",
        json_escape(&rfc3339),
        json_escape(loader_version),
        target.pid,
        thread_id,
        json_escape(&exception_module),
        json_escape(module_basename(&exception_module)),
        json_escape(&exception_symbol),
        json_escape(&parameters),
        environment.json,
        json_escape(owner_type),
        json_escape(if owner_type == "unresolved" { "low" } else { "medium" }),
        json_escape(reason),
        suspect_mods_json,
        mod_stack_frame_json,
        json_escape(&loaded_modules),
        json_escape(&registers),
        json_escape(&stack),
        json_escape(&report_path.display().to_string()),
        json_escape(&dump_path.display().to_string()),
        dump_ok,
        json_escape(&dump_error),
    );
    write_report(&json_path, &json)?;
    Ok(report_path)
}

// All needles below start with an ASCII path delimiter; only the
// subsequent component bytes require case-insensitive comparison.
#[cfg_attr(bloader_optimize, optimize(speed))]
fn find_ascii_path_component(path: &str, needle: &[u8]) -> Option<usize> {
    let bytes = path.as_bytes();
    let first = *needle.first()?;
    bytes.iter().enumerate().find_map(|(offset, &byte)| {
        if byte != first { return None; }
        bytes.get(offset..offset + needle.len())
            .filter(|candidate| candidate.eq_ignore_ascii_case(needle))
            .map(|_| offset)
    })
}
#[cfg_attr(bloader_optimize, optimize(speed))]
fn append_redacted_user_path(path: &str, output: &mut String) {
    // Preserve the existing priority: Windows style before Unix style,
    // and replace only the first matching user segment.
    for (separator, segment, slash) in [
        (b"\\users\\".as_slice(), "\\Users\\<user>", "\\"),
        (b"/users/".as_slice(), "/users/<user>", "/"),
    ] {
        if let Some(index) = find_ascii_path_component(path, separator) {
            // The matched delimiters are ASCII, so slice bounds are UTF-8 boundaries.
            let after = &path[index + separator.len()..];
            output.push_str(&path[..index]);
            output.push_str(segment);
            if let Some(next) = after.find(slash) {
                output.push_str(&after[next..]);
            }
            return;
        }
    }
    output.push_str(path);
}

fn is_mod_module_path(path: &str) -> bool {
    find_ascii_path_component(path, b"\\mods\\").is_some()
        || find_ascii_path_component(path, b"/mods/").is_some()
}

fn module_basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

#[cfg_attr(bloader_optimize, optimize(speed))]
fn suspect_mod_frames(stack: &str) -> (Vec<String>, Option<usize>) {
    let mut names: Vec<String> = Vec::new();
    let mut first = None;
    for line in stack.lines() {
        let Some(rest) = line.strip_prefix('#') else { continue };
        let Some((index_text, after)) = rest.split_once(' ') else { continue };
        let Ok(frame_index) = index_text.parse::<usize>() else { continue };
        let Some(module_end) = after.find("+0x") else { continue };
        let module_path = after[..module_end].trim();
        if !is_mod_module_path(module_path) {
            continue;
        }
        let name = module_basename(module_path);
        if names.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
            continue;
        }
        if first.is_none() {
            first = Some(frame_index);
        }
        names.push(name.to_owned());
    }
    (names, first)
}

fn exception_parameters(record: &EXCEPTION_RECORD) -> String {
    let count = (record.NumberParameters as usize).min(record.ExceptionInformation.len());
    let raw = record.ExceptionInformation[..count]
        .iter()
        .enumerate()
        .map(|(index, value)| format!("param[{index}]=0x{value:X}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    if record.ExceptionCode.0 as u32 == 0xC000_0005 && count >= 2 {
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

fn write_minidump(
    path: &Path,
    pid: u32,
    process: HANDLE,
    thread_id: u32,
    record: &EXCEPTION_RECORD,
    context: &CONTEXT,
) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut record_copy = EXCEPTION_RECORD {
        ExceptionCode: record.ExceptionCode,
        ExceptionFlags: record.ExceptionFlags,
        ExceptionRecord: record.ExceptionRecord,
        ExceptionAddress: record.ExceptionAddress,
        NumberParameters: record.NumberParameters,
        ExceptionInformation: record.ExceptionInformation,
    };
    let mut context_copy = AlignedContext(*context);
    let mut pointers = EXCEPTION_POINTERS {
        ExceptionRecord: &mut record_copy,
        ContextRecord: &mut context_copy.0,
    };
    let info = MINIDUMP_EXCEPTION_INFORMATION {
        ThreadId: thread_id,
        ExceptionPointers: &mut pointers,
        ClientPointers: false.into(),
    };
    let dump_type = MINIDUMP_TYPE(
        MiniDumpNormal.0
            | MiniDumpWithIndirectlyReferencedMemory.0
            | MiniDumpWithThreadInfo.0
            | MiniDumpWithUnloadedModules.0,
    );
    unsafe {
        MiniDumpWriteDump(
            process,
            pid,
            HANDLE(file.as_raw_handle() as *mut _),
            dump_type,
            Some(&info),
            None,
            None,
        )
    }
    .map_err(|error| format!("MiniDumpWriteDump failed: {error}"))
}

fn ensure_symbols_initialized(target: &mut Target) -> bool {
    target.ensure_symbols()
}

fn symbolize_address(target: &mut Target, address: usize) -> String {
    let mut line = if let Some((module, base)) = module_info_from_address(target.process, address) {
        format!("{module}+0x{:X} (0x{address:X})", address.saturating_sub(base))
    } else {
        format!("0x{address:X} <unknown>")
    };

    // The module+offset form above is always usable without symbols/PBAs.
    // Symbol resolution is an optional enrichment.
    if address == 0 || !ensure_symbols_initialized(target) {
        return line;
    }
    if let Some(symbol) = symbol_name_from_address(target.process, address) {
        line.push_str(&format!(" | {symbol}"));
    }
    if let Some(source) = source_line_from_address(target.process, address) {
        line.push_str(&format!(" | {source}"));
    }
    line
}

fn symbol_name_from_address(process: HANDLE, address: usize) -> Option<String> {
    symbol_buffer::symbol_name_from_address(process, address)
}

fn source_line_from_address(process: HANDLE, address: usize) -> Option<String> {
    unsafe {
        let mut displacement = 0u32;
        let mut line = IMAGEHLP_LINEW64::default();
        line.SizeOfStruct = std::mem::size_of::<IMAGEHLP_LINEW64>() as u32;
        SymGetLineFromAddrW64(process, address as u64, &mut displacement, &mut line).ok()?;
        let file = pwstr_to_string(line.FileName.0);
        Some(format!("{}:{} +0x{:X}", file, line.LineNumber, displacement))
    }
}

unsafe extern "system" fn stackwalk_function_table_access(
    process: HANDLE,
    address: u64,
) -> *mut core::ffi::c_void {
    unsafe { SymFunctionTableAccess64(process, address) }
}

unsafe extern "system" fn stackwalk_get_module_base(process: HANDLE, address: u64) -> u64 {
    unsafe { SymGetModuleBase64(process, address) }
}

fn stack_trace(target: &mut Target, thread: HANDLE, context: &CONTEXT) -> String {
    let _ = ensure_symbols_initialized(target);
    let process = target.process;
    let mut ctx = AlignedContext(*context);
    #[cfg(target_arch = "x86_64")]
    let (pc, fp, sp) = (ctx.Rip, ctx.Rbp, ctx.Rsp);
    #[cfg(target_arch = "aarch64")]
    let (pc, fp, sp) = (ctx.Pc, unsafe { ctx.Anonymous.X[29] }, ctx.Sp);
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
        KdHelp: windows::Win32::System::Diagnostics::Debug::KDHELP64::default(),
    };

    let mut lines = Vec::new();
    for index in 0..64 {
        let result = unsafe {
            StackWalk64(
                IMAGE_FILE_MACHINE_NATIVE.0 as u32,
                process,
                thread,
                &mut frame,
                &mut ctx.0 as *mut _ as *mut _,
                None,
                Some(stackwalk_function_table_access),
                Some(stackwalk_get_module_base),
                None,
            )
        };
        if !result.as_bool() || frame.AddrPC.Offset == 0 {
            break;
        }
        lines.push(format!(
            "#{index} {}",
            symbolize_address(target, frame.AddrPC.Offset as usize)
        ));
    }

    if lines.is_empty() {
        "<empty>".to_string()
    } else {
        lines.join("\r\n")
    }
}

fn format_stack(stack: &str, indent: usize) -> String {
    let pad = &"                "[..indent.min(16)];
    if stack == "<empty>" || stack.starts_with('<') {
        return format!("  stack={stack}\n");
    }
    let mut text = String::from("  stack:\n");
    for line in stack.lines().take(64) {
        text.push_str(pad);
        text.push_str(line);
        text.push('\n');
    }
    text
}

fn module_info_from_address(process: HANDLE, address: usize) -> Option<(String, usize)> {
    if address == 0 {
        return None;
    }
    unsafe {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        if VirtualQueryEx(
            process,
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
        let base = module.0 as usize;
        let mut buffer = vec![0u16; 1024];
        let len = K32GetModuleFileNameExW(Some(process), Some(module), &mut buffer) as usize;
        let name = if len == 0 {
            format!("0x{base:X}")
        } else {
            String::from_utf16_lossy(&buffer[..len])
        };
        Some((name, base))
    }
}

fn module_path_from_address(process: HANDLE, address: usize) -> String {
    module_info_from_address(process, address)
        .map(|(path, _)| path)
        .unwrap_or_else(|| "<unknown>".to_string())
}

fn loaded_modules_text(process: HANDLE) -> String {
    unsafe {
        let mut needed = 0u32;
        if EnumProcessModules(process, std::ptr::null_mut(), 0, &mut needed).is_err() || needed == 0 {
            return "<unavailable>".to_string();
        }
        let count = (needed / std::mem::size_of::<HMODULE>() as u32) as usize;
        let count = count.min(1024);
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
            if GetModuleInformation(
                process,
                *module,
                &mut info,
                std::mem::size_of::<MODULEINFO>() as u32,
            )
            .is_err()
            {
                continue;
            }
            let mut buffer = vec![0u16; 1024];
            let len = K32GetModuleFileNameExW(Some(process), Some(*module), &mut buffer) as usize;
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
        lines
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\r\n")
    }
}

#[cfg(target_arch = "x86_64")]
fn register_dump(ctx: &CONTEXT) -> String {
    format!(
        "rip=0x{:X}\r\nrsp=0x{:X}\r\nrbp=0x{:X}\r\nrax=0x{:X}\r\nrbx=0x{:X}\r\nrcx=0x{:X}\r\nrdx=0x{:X}\r\nrsi=0x{:X}\r\nrdi=0x{:X}\r\nr8=0x{:X}\r\nr9=0x{:X}\r\nr10=0x{:X}\r\nr11=0x{:X}\r\nr12=0x{:X}\r\nr13=0x{:X}\r\nr14=0x{:X}\r\nr15=0x{:X}",
        ctx.Rip, ctx.Rsp, ctx.Rbp, ctx.Rax, ctx.Rbx, ctx.Rcx, ctx.Rdx, ctx.Rsi, ctx.Rdi, ctx.R8,
        ctx.R9, ctx.R10, ctx.R11, ctx.R12, ctx.R13, ctx.R14, ctx.R15
    )
}

#[cfg(target_arch = "aarch64")]
fn register_dump(ctx: &CONTEXT) -> String {
    let mut result = format!("pc=0x{:X}\r\nsp=0x{:X}\r\ncpsr=0x{:X}", ctx.Pc, ctx.Sp, ctx.Cpsr);
    for (index, register) in unsafe { ctx.Anonymous.X }.iter().enumerate() {
        let _ = write!(result, "\r\nx{index}=0x{register:X}");
    }
    result
}

fn pwstr_to_string(ptr: *mut u16) -> String {
    if ptr.is_null() {
        return "<unknown>".to_string();
    }
    unsafe {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[cfg_attr(bloader_optimize, optimize(speed))]
fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len().saturating_add(2));
    out.push('"');
    let mut start = 0;
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for (index, byte) in value.bytes().enumerate() {
        let escaped = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0..=0x1f => "\\u00",
            _ => continue,
        };
        // Escaped bytes are ASCII and therefore UTF-8 boundaries.
        out.push_str(&value[start..index]);
        out.push_str(escaped);
        if byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t') {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 15) as usize] as char);
        }
        start = index + 1;
    }
    out.push_str(&value[start..]);
    out.push('"');
    out
}

fn write_report(path: &Path, text: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())
}

fn append_report(path: &Path, text: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(text.as_bytes());
        let _ = file.flush();
    }
}

fn bmcbl_launcher_path() -> Option<PathBuf> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for (subkey, value_name) in [
        ("Software\\BMCBL", "LauncherPath"),
        ("Software\\Classes\\BMCBL.Asset", "AppPath"),
    ] {
        let Ok(key) = hkcu.open_subkey(subkey) else { continue };
        let stored: std::io::Result<String> = key.get_value(value_name);
        if let Ok(path) = stored {
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

fn is_wine_process() -> bool {
    ntdll_handle().is_some_and(|ntdll| {
        unsafe { GetProcAddress(ntdll, PCSTR(b"wine_get_version\0".as_ptr())) }.is_some()
    })
}

fn ntdll_handle() -> Option<HMODULE> {
    (unsafe { GetModuleHandleW(windows::core::w!("ntdll.dll")) }).ok()
}

type WineGetStringFn = unsafe extern "C" fn() -> *const core::ffi::c_char;
type WineGetHostVersionFn =
    unsafe extern "C" fn(*mut *const core::ffi::c_char, *mut *const core::ffi::c_char);

fn sanitize_field(value: &str, max: usize) -> String {
    let mut output = String::with_capacity(value.len().min(max));
    let mut previous_was_space = false;
    for character in value.chars().take(max) {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if character.is_whitespace() {
            if !previous_was_space && !output.is_empty() {
                output.push(' ');
            }
            previous_was_space = true;
        } else {
            output.push(character);
            previous_was_space = false;
        }
    }
    if output.ends_with(' ') { output.pop(); }
    output
}

fn wine_string_export(module: HMODULE, name: &[u8]) -> Option<String> {
    let Some(address) = (unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }) else {
        return None;
    };
    let function: WineGetStringFn =
        unsafe { core::mem::transmute(address as usize as *mut core::ffi::c_void) };
    let raw = unsafe { function() };
    if raw.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy();
    let sanitized = sanitize_field(&text, 256);
    (!sanitized.is_empty()).then_some(sanitized)
}

fn wine_host_version_export(module: HMODULE) -> (Option<String>, Option<String>) {
    let Some(address) = (unsafe {
        GetProcAddress(module, PCSTR(b"wine_get_host_version\0".as_ptr()))
    }) else {
        return (None, None);
    };
    let function: WineGetHostVersionFn =
        unsafe { core::mem::transmute(address as usize as *mut core::ffi::c_void) };
    let mut system: *const core::ffi::c_char = std::ptr::null();
    let mut release: *const core::ffi::c_char = std::ptr::null();
    unsafe {
        function(&mut system, &mut release);
    }
    let convert = |ptr: *const core::ffi::c_char| -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
        let sanitized = sanitize_field(&text, 256);
        (!sanitized.is_empty()).then_some(sanitized)
    };
    (convert(system), convert(release))
}

fn process_image_path(process: HANDLE) -> String {
    let mut short = vec![0u16; 520];
    let len = unsafe { K32GetProcessImageFileNameW(process, &mut short) } as usize;
    if len < short.len() {
        return String::from_utf16_lossy(&short[..len]);
    }
    let mut long = vec![0u16; 32_768];
    let len = unsafe { K32GetProcessImageFileNameW(process, &mut long) } as usize;
    if len >= long.len() {
        return String::new();
    }
    String::from_utf16_lossy(&long[..len])
}

#[cfg_attr(bloader_optimize, optimize(speed))]
fn redact_user_path(path: &str) -> String {
    let mut output = String::with_capacity(path.len());
    append_redacted_user_path(path, &mut output);
    output
}

#[cfg_attr(bloader_optimize, optimize(speed))]
fn game_installation_scope(path: &str) -> &'static str {
    if find_ascii_path_component(path, b"\\users\\").is_some()
        || find_ascii_path_component(path, b"/users/").is_some()
        || find_ascii_path_component(path, b"/home/").is_some()
    {
        "user-profile"
    } else if find_ascii_path_component(path, b"\\program files").is_some()
        || find_ascii_path_component(path, b"\\programdata\\").is_some()
    {
        "machine-shared"
    } else {
        "custom-directory"
    }
}

fn count_local_user_profiles() -> u32 {
    let dir = PathBuf::from("C:\\Users");
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut count = 0u32;
    for entry in entries.take(64).flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "public" | "default" | "default user" | "all users"
        ) {
            continue;
        }
        count += 1;
    }
    count
}

fn read_windows_version_value(value: &str) -> String {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(key) = hklm.open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion") else {
        return "unknown".to_string();
    };
    let stored: std::io::Result<String> = key.get_value(value);
    match stored {
        Ok(text) => sanitize_field(&text, 128),
        Err(_) => "unknown".to_string(),
    }
}

fn redact_line_user_path(line: &str) -> String {
    redact_user_path(line)
}

#[cfg_attr(bloader_optimize, optimize(speed))]
fn redact_text_user_paths(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut first = true;
    for line in text.lines() {
        if !first {
            output.push_str("\r\n");
        }
        first = false;
        append_redacted_user_path(line, &mut output);
    }
    output
}

struct EnvironmentSummary {
    text: String,
    json: String,
}

fn collect_environment(target: &Target) -> EnvironmentSummary {
    let module = ntdll_handle();
    let wine = is_wine_process();
    let (mut wine_version, mut wine_build_id) = ("unknown".to_string(), "unknown".to_string());
    let (mut host_system, mut host_release) = ("unknown".to_string(), "unknown".to_string());
    if wine {
        if let Some(module) = module {
            if let Some(version) = wine_string_export(module, b"wine_get_version\0") {
                wine_version = version;
            }
            if let Some(build_id) = wine_string_export(module, b"wine_get_build_id\0") {
                wine_build_id = build_id;
            }
            let (system, release) = wine_host_version_export(module);
            if let Some(system) = system {
                host_system = system;
            }
            if let Some(release) = release {
                host_release = release;
            }
        }
    }
    let mut runtime_kind = "native-windows".to_string();
    if wine {
        let marker = format!(
            "{} {}",
            wine_version.to_ascii_lowercase(),
            wine_build_id.to_ascii_lowercase()
        );
        runtime_kind = if marker.contains("proton") || marker.contains("steamplay") {
            "proton".to_string()
        } else {
            "wine".to_string()
        };
    }
    let (os_name, os_version, os_build) = if wine {
        (host_system.clone(), host_release.clone(), "wine".to_string())
    } else {
        (
            read_windows_version_value("ProductName"),
            read_windows_version_value("DisplayVersion"),
            read_windows_version_value("CurrentBuild"),
        )
    };
    let processor_arch = match env::var_os("PROCESSOR_ARCHITECTURE") {
        Some(value) => sanitize_field(value.to_str().unwrap_or("unknown"), 32),
        None => "unknown".to_string(),
    };
    let cpu_count = match env::var_os("NUMBER_OF_PROCESSORS") {
        Some(value) => sanitize_field(value.to_str().unwrap_or("unknown"), 16),
        None => "unknown".to_string(),
    };
    let cpu_model = match env::var_os("PROCESSOR_IDENTIFIER") {
        Some(value) => sanitize_field(value.to_str().unwrap_or("unknown"), 128),
        None => "unknown".to_string(),
    };
    let raw_exe = process_image_path(target.process);
    let game_exe = redact_user_path(&raw_exe);
    let scope = game_installation_scope(&raw_exe);
    let user_profiles = count_local_user_profiles();
    let multi_user = user_profiles > 1;
    let os_env = match env::var_os("OS") {
        Some(value) => sanitize_field(value.to_str().unwrap_or("unknown"), 128),
        None => "unknown".to_string(),
    };
    let locale = match env::var_os("LANG") {
        Some(value) => sanitize_field(value.to_str().unwrap_or("unknown"), 64),
        None => "unknown".to_string(),
    };
    let logger_pid = unsafe { GetCurrentProcessId() };
    let timestamp_utc = Utc::now().to_rfc3339();

    let target_arch = std::env::consts::ARCH;
    let text = format!(
        "runtime={runtime_kind}\r\nos_name={os_name}\r\nos_version={os_version}\r\nos_build={os_build}\r\nprocessor_arch={processor_arch}\r\ncpu_count={cpu_count}\r\ncpu_model={cpu_model}\r\ngame_version={}\r\ngame_exe={game_exe}\r\ngame_installation_scope={scope}\r\nmulti_user={multi_user}\r\nlocal_user_profiles={user_profiles}\r\ntarget_arch={target_arch}\r\nos_env={os_env}\r\nlocale={locale}\r\nwine_version={wine_version}\r\nwine_build_id={wine_build_id}\r\nhost_system={host_system}\r\nhost_release={host_release}\r\nlogger_pid={logger_pid}\r\ntimestamp_utc={timestamp_utc}",
        sanitize_field(&target.game_version, 64)
    );
    let json = format!(
        "{{\n    \"runtime\": {},\n    \"os_name\": {},\n    \"os_version\": {},\n    \"os_build\": {},\n    \"processor_arch\": {},\n    \"cpu_count\": {},\n    \"cpu_model\": {},\n    \"game_version\": {},\n    \"game_exe\": {},\n    \"game_installation_scope\": {},\n    \"multi_user\": {multi_user},\n    \"local_user_profiles\": {user_profiles},\n    \"target_arch\": \"{target_arch}\",\n    \"os_env\": {},\n    \"locale\": {},\n    \"wine_version\": {},\n    \"wine_build_id\": {},\n    \"host_system\": {},\n    \"host_release\": {},\n    \"logger_pid\": {logger_pid},\n    \"timestamp_utc\": {}\n  }}",
        json_escape(&runtime_kind),
        json_escape(&os_name),
        json_escape(&os_version),
        json_escape(&os_build),
        json_escape(&processor_arch),
        json_escape(&cpu_count),
        json_escape(&cpu_model),
        json_escape(&sanitize_field(&target.game_version, 64)),
        json_escape(&game_exe),
        json_escape(scope),
        json_escape(&os_env),
        json_escape(&locale),
        json_escape(&wine_version),
        json_escape(&wine_build_id),
        json_escape(&host_system),
        json_escape(&host_release),
        json_escape(&timestamp_utc),
    );
    EnvironmentSummary { text, json }
}

fn notify_bmcbl_crash_window(session: &mut SessionLog) {
    // A Windows executable running under Wine cannot start a Linux-native
    // BMCBL binary through its registry path. Linux BMCBL stays alive while
    // the runner runs and owns its own crash window.
    if is_wine_process() {
        session.line("bmcbl crash window launch skipped reason=wine");
        return;
    }
    let Some(path) = bmcbl_launcher_path() else {
        session.line("bmcbl_launcher_path missing in registry; crash window not launched");
        return;
    };
    if !path.is_file() {
        session.line(&format!(
            "bmcbl_launcher_path is not a file; crash window not launched path={}",
            path.display()
        ));
        return;
    }
    match Command::new(&path).spawn() {
        Ok(_) => session.line(&format!(
            "bmcbl crash window launch requested path={}",
            path.display()
        )),
        Err(error) => session.line(&format!(
            "bmcbl crash window launch failed path={} error={error}",
            path.display()
        )),
    }
}

fn write_startup_error(out_dir: &Path, message: &str) {
    let _ = fs::create_dir_all(out_dir);
    let path = out_dir.join(format!(
        "crash-logger-startup-error-{}.txt",
        Local::now().format("%Y%m%d-%H%M%S-%3f")
    ));
    let text = format!(
        "timestamp={}\r\nphase=logger-startup-error\r\nerror={message}\r\n",
        Local::now().to_rfc3339()
    );
    let _ = fs::write(&path, text);
    eprintln!("BLoaderCrashLogger: {message}");
}


#[cfg(test)]
mod report_text_tests {
    use super::*;

    #[test]
    fn path_redaction_preserves_existing_delimiter_priority_and_unicode() {
        assert_eq!(redact_user_path(r"C:\UsErS\中文\game.exe"), r"C:\Users\<user>\game.exe");
        assert_eq!(redact_line_user_path("/Users/名字/game.exe"), "/users/<user>/game.exe");
        assert_eq!(redact_user_path(r"/users/first/path C:\Users\second\other"),
            r"/users/first/path C:\Users\<user>\other");
        assert_eq!(redact_user_path(r"D:\data\game.exe"), r"D:\data\game.exe");
        assert_eq!(redact_text_user_paths("/users/名字/test\nC:\\Users\\alice\\x\r\n"),
            "/users/<user>/test\r\nC:\\Users\\<user>\\x");
        assert_eq!(redact_text_user_paths(""), "");
    }

    #[test]
    fn report_mod_suspects_remain_unique_in_first_frame_order() {
        let stack = "#2 C:\\Game\\Mods\\Foo.dll+0x1\r\n#3 /game/mods/foo.DLL+0x2\n#4 /game/Mods/中文.dll+0x3";
        assert_eq!(suspect_mod_frames(&stack), (vec!["Foo.dll".into(), "中文.dll".into()], Some(2)));
        assert!(!is_mod_module_path(r"C:\Game\modstuff\foo.dll"));
        assert_eq!(game_installation_scope(r"C:\PROGRAMDATA\Game"), "machine-shared");
    }
}
