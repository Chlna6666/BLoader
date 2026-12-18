mod backend;
mod source;

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

pub use backend::{
    captured_console_output_from, captured_logger_line, captured_mod_output,
    captured_process_output, console_is_ready, debug_message, emergency_error_message,
    emergency_info_message, emergency_warn_message, error_message, game_console_message, is_ready,
    note_process_start, replay_console_message, replay_early_message_at, scoped_debug_message,
    scoped_error_message, scoped_trace_message, scoped_warn_message, set_console_handle,
    set_console_stream_handle, startup_banner, trace_message, warn_message,
};
pub use source::scope_for_frames;

const DEFAULT_ARCHIVE_RETENTION_DAYS: u32 = 7;
const MAX_ARCHIVE_RETENTION_DAYS: u32 = 3650;
const BOOTSTRAP_BACKLOG_LIMIT: usize = 512;

static ARCHIVE_RETENTION_DAYS: AtomicU32 = AtomicU32::new(DEFAULT_ARCHIVE_RETENTION_DAYS);
static EFFECTIVE_LEVEL: AtomicU8 = AtomicU8::new(3);
static LOGGING_CONFIGURED: AtomicBool = AtomicBool::new(false);
static BOOTSTRAP_BACKLOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static MAINTENANCE_LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn debug_enabled() -> bool {
    EFFECTIVE_LEVEL.load(Ordering::Acquire) >= 4
}

fn bootstrap_backlog() -> &'static Mutex<Vec<String>> {
    BOOTSTRAP_BACKLOG.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn set_archive_retention_days(days: u32) {
    let days = normalize_archive_days(days);
    let previous = ARCHIVE_RETENTION_DAYS.swap(days, Ordering::AcqRel);
    if previous != days {
        if let Some(log_dir) = MAINTENANCE_LOG_DIR.get() {
            report_archive_prune(log_dir);
        }
    }
}

pub fn init(configured_level: &str) {
    let (effective_level, valid) = normalize_level(configured_level);
    let level_rank = level_rank(effective_level);
    EFFECTIVE_LEVEL.store(level_rank, Ordering::Release);
    backend::set_console_level(effective_level);

    backend::init(effective_level);
    LOGGING_CONFIGURED.store(true, Ordering::Release);

    let pending = {
        let mut pending = bootstrap_backlog()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut *pending)
    };
    if level_rank >= 4 {
        backend::replay_bootstrap_markers(&pending);
    }
    drop(pending);

    if !valid {
        backend::warn_message(&format!(
            "[logging] invalid log_level={configured_level}; using info"
        ));
    }
    crate::platform::startup_diagnostics::emit(configured_level, effective_level);
}

pub fn write_bootstrap_marker(message: &str) {
    if LOGGING_CONFIGURED.load(Ordering::Acquire) {
        if EFFECTIVE_LEVEL.load(Ordering::Acquire) >= 4 {
            backend::write_bootstrap_marker(message);
        }
        return;
    }

    let mut pending = bootstrap_backlog()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if pending.len() < BOOTSTRAP_BACKLOG_LIMIT {
        pending.push(message.to_string());
    }
}

pub fn info_message(message: &str) {
    if loader_info_is_debug(message) {
        backend::debug_message(message);
    } else {
        backend::info_message(message);
    }
}

pub fn scoped_info_message(scope: &str, message: &str) {
    if scoped_info_is_debug(scope, message) {
        backend::scoped_debug_message(scope, message);
    } else {
        backend::scoped_info_message(scope, message);
    }
}

fn normalize_level(value: &str) -> (&'static str, bool) {
    match value.trim().to_ascii_lowercase().as_str() {
        "error" => ("error", true),
        "warn" | "warning" => ("warn", true),
        "info" => ("info", true),
        "debug" => ("debug", true),
        "trace" => ("trace", true),
        _ => ("info", false),
    }
}

fn level_rank(value: &str) -> u8 {
    match value {
        "error" => 1,
        "warn" => 2,
        "debug" => 4,
        "trace" => 5,
        _ => 3,
    }
}

fn normalize_archive_days(days: u32) -> u32 {
    days.clamp(1, MAX_ARCHIVE_RETENTION_DAYS)
}

/// Only a real, unre-routed directory in the captured game folder is in scope.
/// A reparse point or a changed working directory must not retarget deletion.
fn local_directory(path: &Path) -> bool {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
    }) && path.canonicalize().is_ok_and(|actual| actual == path)
}

/// This never blocks log initialization, opening the game window, or GPU start.
pub fn maintain_after_startup(log_dir: PathBuf) {
    if !crate::platform::file_io_policy::writes_allowed() || !local_directory(&log_dir) {
        return;
    }
    if MAINTENANCE_LOG_DIR.set(log_dir.clone()).is_err() {
        return;
    }

    for name in [
        "mod-registry.json",
        "native-load-status.json",
        "native-load-status.json.tmp",
        "preloader-status.json",
    ] {
        let path = log_dir.join(name);
        if path.canonicalize().is_ok_and(|actual| actual == path) {
            let _ = fs::remove_file(path);
        }
    }
    let retired = log_dir.join("captured-stdio");
    if local_directory(&retired) {
        let _ = fs::remove_dir_all(&retired);
    }
    report_archive_prune(&log_dir);
}

fn report_archive_prune(log_dir: &Path) {
    let pruned = prune_archive_logs(log_dir);
    if pruned != 0 {
        backend::scoped_debug_message(
            "logging",
            &format!(
                "archive cleanup removed {pruned} expired BLoader log file(s) | retention_days={}",
                ARCHIVE_RETENTION_DAYS.load(Ordering::Acquire)
            ),
        );
    }
}

fn prune_archive_logs(log_dir: &Path) -> usize {
    let archive_dir = log_dir.join("archive");
    if !local_directory(&archive_dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&archive_dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;

    for entry in entries.flatten() {
        let leaf = entry.file_name();
        let Some(name) = leaf.to_str() else {
            continue;
        };
        if !name.starts_with("bloader-") || !name.ends_with(".log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        // A settings change during a large scan takes effect before deleting
        // another archive, rather than applying the old policy to all files.
        let max_age = Duration::from_secs(
            u64::from(ARCHIVE_RETENTION_DAYS.load(Ordering::Acquire)) * 86_400,
        );
        if age >= max_age {
            let path = entry.path();
            if path.canonicalize().is_ok_and(|actual| actual == path)
                && fs::remove_file(path).is_ok()
            {
                removed = removed.saturating_add(1);
            }
        }
    }

    removed
}

fn loader_info_is_debug(message: &str) -> bool {
    message.starts_with("[config] Loading configuration file from:")
        || message.starts_with("[config] Hot-reload file watcher active")
        || message.starts_with("Config applied |")
        || message.starts_with("i18n ready:")
        || message.starts_with("Minecraft symbol subsystem:")
        || message.starts_with("Runtime environment:")
        || message.starts_with("Host application:")
        || message.starts_with("Runtime profile:")
        || message.starts_with("Locale=")
        || message.starts_with("[file-redirection]")
        || message.starts_with("[net-hook]")
        || message.starts_with("Loading Mod:")
}

fn scoped_info_is_debug(scope: &str, message: &str) -> bool {
    if scope == "xuser-bridge"
        && (message.starts_with("XUser token/signature request")
            || message.starts_with("BMCBL XUser pipe payload")
            || message.starts_with("early XUser diagnostics replay complete")
            || message.starts_with("XUser Bridge 入口已执行 | protocol="))
    {
        return true;
    }

    if matches!(scope, "native-stdio" | "stdio-capture")
        && message.starts_with("process stdio capture installed")
    {
        return true;
    }

    (scope == "bootstrap" && message.starts_with("Immediate startup execution mode:"))
        || (scope == "premain-gate"
            && message.starts_with("Critical preload phase completed"))
        || (scope == "native-loader"
            && (message.starts_with("LOAD_SUCCESS |") || message.starts_with("SUMMARY |")))
        || (scope == "runtime-ready" && message.starts_with("Delayed Mod readiness uses"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_archive_retention_to_safe_range() {
        assert_eq!(normalize_archive_days(0), 1);
        assert_eq!(normalize_archive_days(7), 7);
        assert_eq!(normalize_archive_days(u32::MAX), MAX_ARCHIVE_RETENTION_DAYS);
    }

    #[test]
    fn normal_log_level_is_not_promoted_to_debug() {
        assert_eq!(normalize_level("info"), ("info", true));
        assert_eq!(normalize_level("debug"), ("debug", true));
        assert_eq!(normalize_level("invalid"), ("info", false));
    }
}
