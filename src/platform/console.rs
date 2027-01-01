// src/core/console.rs
#![allow(dead_code)]
#![allow(non_snake_case)]

use std::fs;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crate::platform::{build_info, console_branding, file_io_policy, i18n, logging};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, WriteFile,
};
use windows::Win32::System::Console::{
    AllocConsole, CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, COORD, ENABLE_ECHO_INPUT,
    ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT,
    ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WRAP_AT_EOL_OUTPUT,
    FillConsoleOutputAttribute, FillConsoleOutputCharacterW, GetConsoleMode, GetStdHandle,
    GetConsoleScreenBufferInfo, GetConsoleWindow, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleCursorPosition, SetConsoleMode, SetConsoleTitleW, SetStdHandle,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DeleteMenu, GetSystemMenu, MF_BYCOMMAND, SC_CLOSE, SW_SHOW, ShowWindow,
};
use windows::core::PCWSTR;

const CLASSIC_SCROLLBACK_LINES: i16 = 12_000;
const BMCBL_TERMINAL_HOST_PID_ENV: &str = "BMCBL_TERMINAL_HOST_PID";
static CONSOLE_WINDOW_READY: AtomicBool = AtomicBool::new(false);
static CONSOLE_LOGGING_READY: AtomicBool = AtomicBool::new(false);
static CONSOLE_STDIO_READY: AtomicBool = AtomicBool::new(false);

#[repr(C)]
#[derive(Clone, Copy)]
struct RawCoord {
    x: i16,
    y: i16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "SetConsoleScreenBufferSize"]
    fn set_console_screen_buffer_size_raw(handle: *mut core::ffi::c_void, size: RawCoord) -> i32;
    #[link_name = "AttachConsole"]
    fn attach_console_raw(process_id: u32) -> i32;
    #[link_name = "WriteConsoleW"]
    fn write_console_w_raw(
        handle: HANDLE, text: *const u16, chars: u32,
        written: *mut u32, reserved: *mut core::ffi::c_void,
    ) -> i32;
}

/// Lightweight pre-main probe. It only reads the existing JSON and never
/// starts the config watcher, rewrites the config, or initializes logging.
pub fn early_console_requested() -> bool {
    let loader_cfg = crate::platform::utils::get_loader_directory().join("config.json");
    let exe_cfg = crate::platform::utils::get_exe_directory().join("config.json");
    let path = if loader_cfg.exists() { loader_cfg } else { exe_cfg };
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    debug_console_enabled_in_json(&content)
}

fn debug_console_enabled_in_json(text: &str) -> bool {
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde_json::Value;

    #[derive(serde::Deserialize)]
    #[serde(field_identifier)]
    enum ConsoleKey {
        #[serde(rename = "enable_debug_console")]
        Enabled,
        #[serde(other)]
        Other,
    }

    struct ConsoleVisitor;
    impl<'de> Visitor<'de> for ConsoleVisitor {
        type Value = bool;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            let mut enabled = false;
            while let Some(key) = map.next_key::<ConsoleKey>()? {
                // Keep the full Value parser for every field, including unknown
                // fields: malformed numbers, nested values and recursion limits
                // must still reject the document. Do not retain the entire map.
                let value = map.next_value::<Value>()?;
                if matches!(key, ConsoleKey::Enabled) {
                    // Match Value's last-wins semantics for duplicate keys.
                    enabled = value.as_bool().unwrap_or(false);
                }
            }
            Ok(enabled)
        }
    }

    let mut de = serde_json::Deserializer::from_str(text);
    let Ok(enabled) = de.deserialize_map(ConsoleVisitor) else {
        return false;
    };
    enabled && de.end().is_ok()
}

pub fn window_ready() -> bool {
    CONSOLE_WINDOW_READY.load(Ordering::Acquire)
}

fn try_attach_bmcbl_terminal_host() -> Option<u32> {
    let pid = std::env::var(BMCBL_TERMINAL_HOST_PID_ENV)
        .ok()?
        .parse::<u32>()
        .ok()?;
    if pid == 0 {
        return None;
    }

    let attached = unsafe { attach_console_raw(pid) != 0 };
    let associated = unsafe { GetConsoleWindow().0 != null_mut() };
    logging::write_bootstrap_marker(&format!(
        "console.bmcbl_terminal_host.attach pid={} attached={} associated={}",
        pid, attached, associated
    ));
    if attached && associated { Some(pid) } else { None }
}

/// Creates or attaches the one and only visible console before the slow
/// PreLoader chain begins. When BMCBL launched the game through Windows
/// Terminal, BLoader joins that terminal with AttachConsole instead of creating
/// a second Console Host window. This stage intentionally does NOT call
/// SetStdHandle, touch stdin, install CRT capture, or otherwise mutate
/// Minecraft process stdio while the premain trampoline owns the startup
/// thread context.
pub unsafe fn init_console_window_early() {
    if CONSOLE_WINDOW_READY.swap(true, Ordering::AcqRel) {
        return;
    }

    let mut window = GetConsoleWindow();
    let mut source = if window.0 != null_mut() {
        "existing-associated"
    } else {
        "none"
    };

    if window.0 == null_mut()
        && let Some(host_pid) = try_attach_bmcbl_terminal_host()
    {
        window = GetConsoleWindow();
        if window.0 != null_mut() {
            source = "bmcbl-windows-terminal";
            logging::write_bootstrap_marker(&format!(
                "console.early.windows_terminal.ready host_pid={host_pid}"
            ));
        }
    }

    if window.0 == null_mut() {
        if AllocConsole().is_err() {
            CONSOLE_WINDOW_READY.store(false, Ordering::Release);
            logging::write_bootstrap_marker("console.early.alloc.failed");
            return;
        }
        window = GetConsoleWindow();
        source = "allocated-once";
    }

    set_runtime_console_title();
    if window.0 != null_mut() {
        let menu = GetSystemMenu(window, false);
        if !menu.is_invalid() {
            let _ = DeleteMenu(menu, SC_CLOSE, MF_BYCOMMAND);
        }
        let _ = ShowWindow(window, SW_SHOW);
    }

    let h_conout = open_conout();
    if !h_conout.is_invalid() {
        configure_output(h_conout);
        configure_classic_scrollback(h_conout);
        if source != "allocated-once" {
            clear_joined_console_history(h_conout);
        }
        render_branding(
            h_conout,
            visible_columns(h_conout),
            console_has_vt(h_conout),
            true,
        );
        // Console Host / Windows Terminal already owns window moves and reflow.
        // Never repaint the entire screen here: doing so destroys scrollback.
    }

    logging::write_bootstrap_marker(&format!(
        "console.early.window.ready source={} process_stdio=false crt_capture=false",
        source
    ));
}

/// Connects BLoader's own structured logging sink to the already-created or
/// attached console. Safe to call before Minecraft OEP because it does not
/// change the process-wide standard handles.
pub unsafe fn activate_console_logging() {
    if CONSOLE_LOGGING_READY.swap(true, Ordering::AcqRel) {
        return;
    }
    if !window_ready() {
        CONSOLE_LOGGING_READY.store(false, Ordering::Release);
        return;
    }

    let h_conout = open_conout();
    if h_conout.is_invalid() {
        CONSOLE_LOGGING_READY.store(false, Ordering::Release);
        return;
    }

    configure_output(h_conout);
    // i18n is not configured during the priority native preload stage.
    // Attach the log sink now; publish localized host identity after OEP.
    logging::set_console_handle(h_conout);
    // Do not install process-global WriteConsole/WriteFile detours before
    // deciding whether native PreLoader owns this console. In delegated mode
    // the live Win32/CRT observers are installed separately before LoadLibraryW.
    logging::scoped_debug_message(
        "console",
        &format!(
            "runtime console logging ready (backend=attached-early-single-window, columns={}, file_io={}, process_stdio=false)",
            visible_columns(h_conout),
            file_io_policy::mode_label(),
        ),
    );
}

/// Supply missing Win32 stdout/stderr handles before PreLoader initializes.
/// This is deliberately narrower than CRT descriptor rebinding (_dup2,
/// freopen, setvbuf): altering an existing FILE* while LeviLamina has
/// asynchronous logger threads has caused process crashes. Existing inherited
/// pipes and redirected files remain untouched.
pub unsafe fn prepare_native_loader_std_handles() {
    if !window_ready() || !logging::console_is_ready() {
        return;
    }
    let stdout_missing = GetStdHandle(STD_OUTPUT_HANDLE)
        .map_or(true, |handle| handle.is_invalid());
    let stderr_missing = GetStdHandle(STD_ERROR_HANDLE)
        .map_or(true, |handle| handle.is_invalid());
    if !stdout_missing && !stderr_missing {
        return;
    }
    let h_conout = open_conout();
    if h_conout.is_invalid() {
        logging::scoped_warn_message("console", "PreLoader stdout/stderr cannot use CONOUT$");
        return;
    }
    let stdout_bound = stdout_missing && SetStdHandle(STD_OUTPUT_HANDLE, h_conout).is_ok();
    let stderr_bound = stderr_missing && SetStdHandle(STD_ERROR_HANDLE, h_conout).is_ok();
    logging::scoped_debug_message(
        "console",
        &format!(
            "native-loader std handles: repaired_stdout={stdout_bound} repaired_stderr={stderr_bound} existing_redirection=preserved crt_descriptors=untouched"
        ),
    );
}

/// Returns the actual Win32 standard-handle state. A file/pipe is not
/// necessarily an error: the caller may have inherited a redirect.
pub fn native_loader_stdout_kind() -> &'static str {
    let Ok(handle) = (unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }) else {
        return "absent";
    };
    if handle.is_invalid() {
        return "absent";
    }
    let mut mode = CONSOLE_MODE(0);
    if unsafe { GetConsoleMode(handle, &mut mode) }.is_ok() {
        "console"
    } else {
        "redirected-or-unavailable"
    }
}

/// Binds Minecraft's process standard handles only after OEP has been released.
/// The console window already exists, so this operation never creates another
/// window and never calls FreeConsole/AllocConsole.
pub unsafe fn bind_process_stdio() {
    if CONSOLE_STDIO_READY.swap(true, Ordering::AcqRel) {
        return;
    }
    if !window_ready() {
        CONSOLE_STDIO_READY.store(false, Ordering::Release);
        return;
    }

    let h_conout = open_conout();
    let h_conin = open_conin();

    if !h_conout.is_invalid() {
        configure_output(h_conout);
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, h_conout);
        let _ = SetStdHandle(STD_ERROR_HANDLE, h_conout);
    }

    if !h_conin.is_invalid() {
        let _ = SetStdHandle(STD_INPUT_HANDLE, h_conin);
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(h_conin, &mut mode).is_ok() {
            let _ = SetConsoleMode(
                h_conin,
                CONSOLE_MODE(
                    mode.0
                        | ENABLE_EXTENDED_FLAGS.0
                        | ENABLE_LINE_INPUT.0
                        | ENABLE_ECHO_INPUT.0
                        | ENABLE_PROCESSED_INPUT.0
                        | ENABLE_QUICK_EDIT_MODE.0,
                ),
            );
        }
    }

    logging::scoped_debug_message(
        "console",
        "runtime console stdio bound (phase=post-oep, allocation=none, realloc=false)",
    );
}

/// Full initialization path used by late-attach scenarios where Minecraft OEP
/// is already running and there is no premain context to protect.
pub unsafe fn init_console() {
    init_console_window_early();
    activate_console_logging();
    bind_process_stdio();
    emit_runtime_identity();
}

fn open_conout() -> HANDLE {
    unsafe {
        CreateFileW(
            windows::core::w!("CONOUT$"),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .unwrap_or_default()
    }
}

fn open_conin() -> HANDLE {
    unsafe {
        CreateFileW(
            windows::core::w!("CONIN$"),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .unwrap_or_default()
    }
}

fn configure_output(handle: HANDLE) {
    if handle.is_invalid() {
        return;
    }
    unsafe {
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(handle, &mut mode).is_ok() {
            let _ = SetConsoleMode(
                handle,
                CONSOLE_MODE(
                    mode.0
                        | ENABLE_PROCESSED_OUTPUT.0
                        | ENABLE_WRAP_AT_EOL_OUTPUT.0
                        | ENABLE_VIRTUAL_TERMINAL_PROCESSING.0,
                ),
            );
        }
    }
}

fn configure_classic_scrollback(handle: HANDLE) {
    if handle.is_invalid() {
        return;
    }
    unsafe {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(handle, &mut info).is_ok() {
            let window_width = info.srWindow.Right.saturating_sub(info.srWindow.Left) + 1;
            let width = info.dwSize.X.max(window_width).max(1);
            let height = info.dwSize.Y.max(CLASSIC_SCROLLBACK_LINES);
            let _ = set_console_screen_buffer_size_raw(handle.0, RawCoord { x: width, y: height });
        }
    }
}

/// BLoader usually joins a terminal that still holds the previous session's
/// scrollback (BMCBL keeps one terminal across game launches), so wipe the
/// whole buffer before the branding banner renders. A freshly allocated
/// console is already empty and skips this.
fn clear_joined_console_history(handle: HANDLE) {
    if handle.is_invalid() {
        return;
    }
    unsafe {
        if console_has_vt(handle) {
            let _ = write_all_handle(handle, b"\x1b[0m\x1b[2J\x1b[3J\x1b[H");
            return;
        }
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(handle, &mut info).is_err() {
            return;
        }
        let total = i32::from(info.dwSize.X) * i32::from(info.dwSize.Y);
        if total <= 0 {
            return;
        }
        let start = COORD { X: 0, Y: 0 };
        let mut written = 0u32;
        let _ = FillConsoleOutputCharacterW(
            handle,
            u16::from(b' '),
            total as u32,
            start,
            &mut written,
        );
        let _ = FillConsoleOutputAttribute(
            handle,
            info.wAttributes.0,
            total as u32,
            start,
            &mut written,
        );
        let _ = SetConsoleCursorPosition(handle, start);
    }
}

fn render_branding(handle: HANDLE, columns: usize, ansi: bool, clear: bool) {
    if clear && ansi {
        let _ = write_all_handle(handle, b"\x1b[0m\x1b[2J\x1b[H");
    }
    for line in console_branding::render_banner(columns, ansi) {
        let _ = write_all_handle(handle, line.as_bytes());
        let _ = write_all_handle(handle, b"\r\n");
    }
}

fn emit_runtime_identity() {
    let host_version = file_io_policy::host_version().unwrap_or("unknown");
    let debug_destination = if file_io_policy::writes_allowed() {
        "logs/latest.log"
    } else {
        "OutputDebugString"
    };

    logging::scoped_info_message(
        "loader",
        &format!("{}: {}", i18n::tr("console.info.version"), build_info::VERSION),
    );
    logging::scoped_info_message(
        "loader",
        &format!("{}: {}", i18n::tr("console.info.license"), build_info::LICENSE),
    );
    logging::scoped_info_message(
        "loader",
        &format!("{}: {}", i18n::tr("console.info.repository"), build_info::REPOSITORY),
    );
    logging::scoped_info_message(
        "game-stdio",
        &format!("{}: {host_version}", i18n::tr("console.info.version")),
    );
    logging::scoped_info_message(
        "loader",
        &format!("{}: {}", i18n::tr("console.info.locale"), i18n::current_locale()),
    );
    logging::scoped_info_message(
        "loader",
        &format!(
            "{}: {}",
            i18n::tr("console.banner.file_io"),
            file_io_policy::mode_label()
        ),
    );
    logging::scoped_info_message(
        "loader",
        &format!(
            "{}: {}",
            i18n::tr("console.banner.log_file"),
            debug_destination
        ),
    );
}

fn replay_pre_main_load_state() {
    let mods = crate::platform::mod_diagnostics::all_mods();
    let preload_count = mods.iter().filter(|m| m.kind == "preload").count();
    if preload_count > 0 {
        logging::scoped_info_message(
            "mod:PreLoader",
            &i18n::tr("console.preloader.detected")
                .replace("{count}", &preload_count.to_string()),
        );
        let loaded = mods
            .iter()
            .filter(|m| m.kind == "preload" && m.state == "loaded")
            .count();
        if loaded > 0 {
            logging::scoped_info_message(
                "mod:PreLoader",
                &i18n::tr("console.preloader.active")
                    .replace("{count}", &loaded.to_string()),
            );
        }
    } else {
        logging::scoped_info_message("mod:PreLoader", &i18n::tr("console.preloader.none"));
    }

    logging::scoped_info_message("mod:Proxy", &i18n::tr("console.proxy.route"));
}

fn replay_mod_inventory() {
    let mut mods = crate::platform::mod_diagnostics::all_mods();
    mods.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));

    for identity in &mods {
        let scope = format!("mod:{}", identity.name);
        let version = identity.version.as_deref().unwrap_or("unknown");
        logging::scoped_info_message(
            &scope,
            &format!(
                "{} {version} ({})",
                i18n::tr("console.mod.discovered"),
                identity.kind
            ),
        );
        match identity.state.as_str() {
            "loaded" => logging::scoped_info_message(
                &scope,
                &format!("Loaded {version} ({})", identity.kind),
            ),
            "failed" => logging::scoped_error_message(&scope, &i18n::tr("console.mod.failed")),
            "crashed" => logging::scoped_error_message(&scope, &i18n::tr("console.mod.crashed")),
            "loading" => logging::scoped_info_message(&scope, &i18n::tr("console.mod.loading")),
            _ => {}
        }
    }

    let discovered = mods.len();
    let loaded = mods.iter().filter(|m| m.state == "loaded").count();
    let failed = mods
        .iter()
        .filter(|m| matches!(m.state.as_str(), "failed" | "crashed"))
        .count();
    let text = i18n::tr("console.mods.summary")
        .replace("{discovered}", &discovered.to_string())
        .replace("{loaded}", &loaded.to_string())
        .replace("{failed}", &failed.to_string());
    logging::info_message(&text);
}

pub fn publish_runtime_state() {
    replay_pre_main_load_state();
    replay_mod_inventory();
}

fn visible_columns(handle: HANDLE) -> usize {
    if handle.is_invalid() {
        return 80;
    }
    unsafe {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(handle, &mut info).is_ok() {
            let width = i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1;
            if width > 0 {
                return width as usize;
            }
        }
    }
    80
}

fn console_has_vt(handle: HANDLE) -> bool {
    unsafe {
        let mut mode = CONSOLE_MODE(0);
        GetConsoleMode(handle, &mut mode).is_ok()
            // Legacy consoles must get plain banner output, not raw escape
            // sequences. VT rendering also requires processed output.
            && (mode.0 & (ENABLE_VIRTUAL_TERMINAL_PROCESSING.0 | ENABLE_PROCESSED_OUTPUT.0))
                == (ENABLE_VIRTUAL_TERMINAL_PROCESSING.0 | ENABLE_PROCESSED_OUTPUT.0)
    }
}

fn write_all_handle(handle: HANDLE, mut bytes: &[u8]) -> bool {
    if handle.is_invalid() {
        return false;
    }
    let mut mode = CONSOLE_MODE(0);
    if unsafe { GetConsoleMode(handle, &mut mode) }.is_ok() {
        // The early banner is also UTF-8 text; it runs before the regular
        // logging sink is attached and must not depend on the console code page.
        let text = String::from_utf8_lossy(bytes);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut offset = 0;
        while offset < wide.len() {
            let mut end = (offset + 8192).min(wide.len());
            if end < wide.len() && (0xD800..=0xDBFF).contains(&wide[end - 1]) {
                end -= 1;
            }
            let mut written = 0u32;
            if unsafe {
                write_console_w_raw(
                    handle, wide[offset..end].as_ptr(), (end - offset) as u32,
                    &mut written, std::ptr::null_mut(),
                )
            } == 0 || written == 0 {
                return false;
            }
            offset += written as usize;
        }
        return true;
    }
    while !bytes.is_empty() {
        let mut written = 0u32;
        if unsafe { WriteFile(handle, Some(bytes), Some(&mut written), None) }.is_err()
            || written == 0
        {
            return false;
        }
        bytes = &bytes[written as usize..];
    }
    true
}

fn set_runtime_console_title() {
    let host_version = file_io_policy::host_version().unwrap_or("unknown");
    let title = format!(
        "BLoader {} · Minecraft {} · Runtime Console",
        build_info::VERSION,
        host_version
    );
    let wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SetConsoleTitleW(PCWSTR(wide.as_ptr()));
    }
}

pub fn start_input_listener() {
    let _ = thread::Builder::new()
        .name("bloader-console-input".to_string())
        .spawn(|| {
            thread::sleep(Duration::from_millis(100));
        });
}

#[cfg(test)]
mod early_console_json_tests {
    use super::debug_console_enabled_in_json;

    fn original(text: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|value| value.get("enable_debug_console").and_then(serde_json::Value::as_bool))
            .unwrap_or(false)
    }

    #[test]
    fn early_console_matches_value_parser() {
        for text in [
            "{}", "[]", "null", "true",
            r#"{"enable_debug_console":true}"#,
            r#"{"enable_debug_console":false}"#,
            r#"{"enable_debug_console":true,"enable_debug_console":null}"#,
            r#"{"enable_debug_console":false,"enable_debug_console":true}"#,
            r#"{"enable_debug\u005fconsole":true}"#,
            r#"{"enable_debug_console":true} garbage"#,
            r#"{"enable_debug_console":true,"nested":[1,]}"#,
            r#"{"enable_debug_console":true,"nested":1e999}"#,
            r#"{"enable_debug_console":true,"nested":"\ud800"}"#,
            r#"{"enable_debug_console":true,"nested":{"enable_debug_console":false}}"#,
        ] {
            assert_eq!(debug_console_enabled_in_json(text), original(text), "{text}");
        }
        for depth in 0..150 {
            for (open, close) in [("[", "]"), (r#"{"key":"#, "}")] {
                // Validate recursion limits for nested unknown fields as before.
                let text = format!(
                    r#"{{"enable_debug_console":true,"nested":{}0{}}}"#,
                    open.repeat(depth), close.repeat(depth),
                );
                assert_eq!(debug_console_enabled_in_json(&text), original(&text), "depth {depth}");
            }
        }
    }
}