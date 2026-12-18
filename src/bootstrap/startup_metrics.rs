//! INFO startup summary and opt-in telemetry; no command line or frame hooks.

use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicI64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        GetFileInformationByHandle,
    },
    System::{
        ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
        Threading::GetCurrentProcess,
    },
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

static DLL_ATTACH_QPC: AtomicI64 = AtomicI64::new(0);
static PRELOAD_BEGIN_QPC: AtomicI64 = AtomicI64::new(0);
static PRELOAD_END_QPC: AtomicI64 = AtomicI64::new(0);
static QPC_FREQUENCY: OnceLock<i64> = OnceLock::new();
static TRACE: OnceLock<Tracer> = OnceLock::new();

struct Tracer {
    spawn_request: Option<i64>,
    boot_before: Option<Memory>,
    output: SyncSender<Report>,
}

#[derive(Clone, Copy)]
enum Stage {
    OriginalEntryReady,
    LateAttachReady,
    Failed,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::OriginalEntryReady => "original_entry_release_ready",
            Self::LateAttachReady => "late_attach_complete",
            Self::Failed => "bootstrap_failed",
        }
    }
}

#[derive(Serialize)]
struct Report {
    schema: u8,
    outcome: &'static str,
    spawn_request_to_dll_ms: Option<f64>,
    dll_to_preload_begin_ms: Option<f64>,
    preload_duration_ms: Option<f64>,
    dll_to_original_entry_release_ms: Option<f64>,
    spawn_request_to_original_entry_release_ms: Option<f64>,
    dll_to_late_attach_complete_ms: Option<f64>,
    presentation: &'static str,
    first_present_ms: Option<f64>,
    working_set_and_commit_at_config: Option<Memory>,
    working_set_and_commit_at_end: Option<Memory>,
}

#[derive(Clone, Copy, Serialize)]
struct Memory {
    private_commit_bytes: usize,
    resident_working_set_bytes: usize,
    peak_resident_working_set_bytes: usize,
}

fn qpc() -> i64 {
    let mut result = 0;
    if unsafe { QueryPerformanceCounter(&mut result) } == 0 {
        return 0;
    }
    result
}

fn qpc_frequency() -> i64 {
    *QPC_FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 {
            return 0;
        }
        frequency
    })
}

/// In DllMain this is only one time read and an atomic store.
pub fn record_attach() {
    DLL_ATTACH_QPC.store(qpc(), Ordering::Relaxed);
}

pub fn enable_if_requested() {
    if !std::env::var_os("BLOADER_STARTUP_METRICS").is_some_and(|v| v == "1")
        || !crate::platform::file_io_policy::writes_allowed()
    {
        return;
    }
    let Ok(root) = crate::platform::utils::get_exe_directory().canonicalize() else {
        return;
    };
    let dll = DLL_ATTACH_QPC.load(Ordering::Relaxed);
    let frequency = qpc_frequency();
    if dll <= 0 || frequency <= 0 {
        return;
    }
    // Only a cooperating launcher may provide a spawn-request timestamp.
    // Do not interpret wall-clock process creation or another computer's ticks.
    let spawn_request = std::env::var("BLOADER_STARTUP_LAUNCH_QPC")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&tick| valid_launch(tick, dll, frequency));
    let boot_before = memory();
    // Open the scoped output before custom file hooks. The writer owns a
    // handle and cannot be redirected later by a change of working directory.
    let mut file = match open_output(&root) {
        Ok(file) => file,
        Err(error) => {
            crate::platform::logging::scoped_warn_message(
                "startup-metrics",
                &format!("Startup metrics destination unavailable: {}", error.kind()),
            );
            return;
        }
    };
    let (output, reader) = sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .name("bloader-startup-timing".into())
        .spawn(move || {
            if let Ok(report) = reader.recv_timeout(std::time::Duration::from_secs(180)) {
                if let Err(error) = append(&mut file, &report) {
                    crate::platform::logging::scoped_warn_message(
                        "startup-metrics",
                        &format!("Startup metrics output unavailable: {}", error.kind()),
                    );
                }
            }
        })
    {
        crate::platform::logging::scoped_warn_message(
            "startup-metrics",
            &format!("Startup metrics worker unavailable: {}", error.kind()),
        );
        return;
    }
    let _ = TRACE.set(Tracer {
        spawn_request,
        boot_before,
        output,
    });
}

fn valid_launch(tick: i64, dll: i64, frequency: i64) -> bool {
    tick > 0 && tick <= dll && dll - tick <= 180i64.saturating_mul(frequency)
}

pub fn mark_preloads(beginning: bool) {
    let slot = if beginning {
        &PRELOAD_BEGIN_QPC
    } else {
        &PRELOAD_END_QPC
    };
    slot.store(qpc(), Ordering::Relaxed);
}

fn millis(begin: i64, end: i64, frequency: i64) -> Option<f64> {
    (begin > 0 && end >= begin && frequency > 0)
        .then(|| (end - begin) as f64 * 1_000.0 / frequency as f64)
}

/// Called at the final trampoline boundary, not when an HWND happens to exist.
pub fn finish(original_entry_release: bool) {
    publish(if original_entry_release {
        Stage::OriginalEntryReady
    } else {
        Stage::LateAttachReady
    });
}

pub fn failed() {
    publish(Stage::Failed);
}

fn summary(
    stage: Stage,
    before_preload: Option<f64>,
    preload: Option<f64>,
    total: Option<f64>,
) -> String {
    let timing = |value: Option<f64>| match value {
        Some(ms) => format!("{ms:.1} ms"),
        None => "not observed".to_owned(),
    };
    format!(
        "Startup timing | state={} | before_preload={} | preload={} | total={} | first_present=not observed",
        stage.label(),
        timing(before_preload),
        timing(preload),
        timing(total),
    )
}

fn publish(stage: Stage) {
    let end = qpc();
    let frequency = qpc_frequency();
    let dll = DLL_ATTACH_QPC.load(Ordering::Relaxed);
    let begin_preload = PRELOAD_BEGIN_QPC.load(Ordering::Relaxed);
    let end_preload = PRELOAD_END_QPC.load(Ordering::Relaxed);
    let delta = |start, finish| millis(start, finish, frequency);
    let before_preload = delta(dll, begin_preload);
    let preload = delta(begin_preload, end_preload);
    let total = delta(dll, end);
    let line = summary(stage, before_preload, preload, total);
    match stage {
        Stage::Failed => crate::platform::logging::scoped_warn_message("startup", &line),
        _ => crate::platform::logging::scoped_info_message("startup", &line),
    }

    let Some(trace) = TRACE.get() else {
        return;
    };
    let boot_end = memory();
    let actual_gate = if matches!(stage, Stage::OriginalEntryReady) {
        end
    } else {
        0
    };
    let _ = trace.output.try_send(Report {
        schema: 1,
        outcome: stage.label(),
        spawn_request_to_dll_ms: trace.spawn_request.and_then(|start| delta(start, dll)),
        dll_to_preload_begin_ms: before_preload,
        preload_duration_ms: preload,
        dll_to_original_entry_release_ms: delta(dll, actual_gate),
        spawn_request_to_original_entry_release_ms: trace
            .spawn_request
            .and_then(|start| delta(start, actual_gate)),
        dll_to_late_attach_complete_ms: if matches!(stage, Stage::LateAttachReady) {
            total
        } else {
            None
        },
        presentation: "not_observed",
        first_present_ms: None,
        working_set_and_commit_at_config: trace.boot_before,
        working_set_and_commit_at_end: boot_end,
    });
}

fn memory() -> Option<Memory> {
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut info = PROCESS_MEMORY_COUNTERS_EX {
        cb: size,
        ..Default::default()
    };
    unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut info as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    }
    .as_bool()
    .then_some(Memory {
        private_commit_bytes: info.PrivateUsage,
        resident_working_set_bytes: info.WorkingSetSize,
        peak_resident_working_set_bytes: info.PeakWorkingSetSize,
    })
}

fn open_output(root: &Path) -> std::io::Result<File> {
    use std::io::{Error, ErrorKind};
    const REPARSE: u32 = FILE_ATTRIBUTE_REPARSE_POINT.0;
    let mut dir = PathBuf::from(root);
    for part in ["logs", "bloader"] {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.file_attributes() & REPARSE != 0 || dir.canonicalize()? != dir {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "startup metrics directory changed",
            ));
        }
    }
    let path = dir.join("startup-timing.jsonl");
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&path)?;
    let meta = file.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(
        |_| {
            Error::new(
                ErrorKind::PermissionDenied,
                "startup metrics identity unavailable",
            )
        },
    )?;
    if !meta.is_file()
        || meta.file_attributes() & REPARSE != 0
        || info.nNumberOfLinks != 1
        || path.canonicalize()? != path
    {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "startup metrics destination changed",
        ));
    }
    Ok(file)
}

fn append(file: &mut File, report: &Report) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(report).map_err(std::io::Error::other)?;
    line.push(b'\n');
    file.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_and_inverted_timestamps_never_become_fake_zeroes() {
        assert_eq!(millis(10, 30, 1_000), Some(20.0));
        assert_eq!(millis(0, 30, 1_000), None);
        assert_eq!(millis(30, 10, 1_000), None);
        assert!(!valid_launch(20_000, 15_000, 1000));
        assert!(valid_launch(1_000, 176_000, 1000));
        assert!(!valid_launch(1_000, 182_000, 1000));
    }

    #[test]
    fn info_summary_does_not_claim_presentation_or_completed_failed_stages() {
        let info = summary(Stage::OriginalEntryReady, Some(13.7), Some(2.5), Some(19.8));
        assert_eq!(
            info,
            "Startup timing | state=original_entry_release_ready | before_preload=13.7 ms | preload=2.5 ms | total=19.8 ms | first_present=not observed"
        );
        let failure = summary(Stage::Failed, None, None, Some(10.0));
        assert!(failure.contains("state=bootstrap_failed"));
        assert!(failure.contains("preload=not observed"));
        assert!(failure.contains("first_present=not observed"));
        assert!(!failure.contains("original_entry_release_ready"));
    }
}
