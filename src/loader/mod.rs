mod registry;

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryA, LoadLibraryW,
};
use windows::core::{PCSTR, PCWSTR};

use crate::bootstrap::runtime_ready::{self, ReadyLevel};
use crate::platform::{
    file_io_policy, logging, mod_diagnostics, native_stdio,
};

#[derive(Serialize, Deserialize)]
struct ModManifest {
    #[serde(default)]
    id: Option<String>,
    name: String,
    entry: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "type")]
    #[serde(default)]
    mod_type: String,
    #[serde(default)]
    api_version: Option<u32>,
    #[serde(default)]
    inject_delay_ms: Option<u64>,
    #[serde(default)]
    inject_min_frames: Option<usize>,
    #[serde(default)]
    inject_ready: Option<String>,
    #[serde(default)]
    requires_symbol_pack: bool,
    #[serde(default)]
    required_symbols: Vec<String>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    verify_exports: Vec<String>,
    #[serde(default)]
    verify_modules: Vec<String>,
    #[serde(default)]
    notify_success: bool,
    #[serde(default)]
    log_aliases: Vec<String>,
    /// BLoader's own dependency IDs; do not reinterpret LeviLamina's
    /// versioned 'dependencies' field (it has a different schema).
    #[serde(default)]
    bloader_dependencies: Vec<String>,
}

#[derive(Deserialize)]
struct ManifestBundle {
    manifest: ModManifest,
}

struct PreloadMod {
    id: String,
    name: String,
    dependencies: Vec<String>,
    version: Option<String>,
    kind: String,
    dll_path: PathBuf,
    log_aliases: Vec<String>,
    required: bool,
    verify_exports: Vec<String>,
    verify_modules: Vec<String>,
    notify_success: bool,
}

impl PreloadMod {
    fn from_manifest(manifest: ModManifest, dll_path: PathBuf) -> Self {
        Self {
            id: manifest.id.unwrap_or_else(|| manifest.name.clone()),
            name: manifest.name,
            dependencies: manifest.bloader_dependencies,
            version: manifest.version,
            kind: manifest.mod_type,
            dll_path,
            log_aliases: manifest.log_aliases,
            required: manifest.required,
            verify_exports: manifest.verify_exports,
            verify_modules: manifest.verify_modules,
            notify_success: manifest.notify_success,
        }
    }
}

struct HotMod {
    native: PreloadMod,
    inject_delay_ms: u64,
    ready_level: ReadyLevel,
}

#[derive(Default)]
struct DiscoveredMods {
    hot: Vec<HotMod>,
}

const MOD_TYPE_MOD_PRELOAD: &str = "mod-preload";
const MOD_TYPE_MOD_NATIVE: &str = "mod-native";
const MOD_TYPE_HOT_NATIVE: &str = "hot-native";
const MOD_TYPE_HOT_INJECT: &str = "hot-inject";

const HOT_INJECT_DEFAULT_DELAY_MS: u64 = 15_000;
const HOT_INJECT_WAIT_TIMEOUT: Duration = Duration::from_secs(180);

static NATIVE_LOAD_REPORTS: OnceLock<Mutex<Option<Vec<NativeLoadReport>>>> = OnceLock::new();
static NATIVE_PRELOAD_SUMMARY: OnceLock<NativePreloadSummary> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct NativePreloadSummary {
    pub discovered: usize,
    pub attempted: usize,
    pub verified: usize,
    pub failed: usize,
    pub required_failed: usize,
    pub success_notifications: usize,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum NativeLoadState {
    Verified,
    Failed,
    AlreadyVerified,
}

#[derive(Clone, Debug, Serialize)]
struct NativeLoadReport {
    name: String,
    phase: String,
    required: bool,
    notify_success: bool,
    expected_path: String,
    resolved_path: Option<String>,
    loader_api: Option<String>,
    module_handle: Option<String>,
    state: NativeLoadState,
    stage: String,
    detail: String,
    verified_exports: Vec<String>,
    verified_modules: Vec<String>,
    elapsed_ms: u128,
}

impl NativeLoadReport {
    fn new(
        name: String,
        phase: &str,
        expected: &Path,
        required: bool,
        notify_success: bool,
    ) -> Self {
        Self {
            name,
            phase: phase.into(),
            required,
            notify_success,
            expected_path: expected.display().to_string(),
            resolved_path: None,
            loader_api: None,
            module_handle: None,
            state: NativeLoadState::Failed,
            stage: String::new(),
            detail: String::new(),
            verified_exports: Vec::new(),
            verified_modules: Vec::new(),
            elapsed_ms: 0,
        }
    }

    fn failed(mut self, stage: &str, detail: impl Into<String>) -> Self {
        self.stage = stage.into();
        self.detail = detail.into();
        self
    }

    fn fail(mut self, stage: &str, detail: impl Into<String>, started: Instant) -> Self {
        self.elapsed_ms = started.elapsed().as_millis();
        self.failed(stage, detail)
    }
}

const BLOADER_MANIFEST: &str = "bloader.json";

fn packaged_manifest_path(package: &Path, shared: bool) -> Option<PathBuf> {
    let sidecar = package.join(BLOADER_MANIFEST);
    if sidecar.is_file() {
        return Some(sidecar);
    }
    if shared {
        return None;
    }
    let manifest = package.join("manifest.json");
    manifest.is_file().then_some(manifest)
}

pub unsafe fn load_mod_preloads_before_oep(game_dir: &Path) -> NativePreloadSummary {
    let mut summary = NativePreloadSummary::default();
    let mut native_preloads = Vec::new();
    // The shared mods/ directory accepts only BLoader sidecars. Do not let
    // LeviLamina consume our private mod-preload type from manifest.json.
    for (mods_dir, shared) in [
        (bloader_mods_dir(game_dir), false),
        (game_dir.join("mods"), true),
    ] {
        let (failed, required_failed) = discover(&mods_dir, shared, true, |manifest, dll_path| {
            let preload = PreloadMod::from_manifest(manifest, dll_path);
            let _ = diagnostics_identity(&preload);
            native_preloads.push(preload);
        });
        summary.failed += failed;
        summary.required_failed += required_failed;
    }
    summary.discovered = native_preloads.len();

    native_preloads.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.dll_path.cmp(&b.dll_path))
    });

    let mut ready = ready_mod_ids();
    let plan = plan_preload_mods(&native_preloads, &ready);
    for (index, reason) in plan.rejected {
        let preload = &native_preloads[index];
        record_dependency_failure(preload, "mod_preload", reason);
        summary.failed += 1;
        if preload.required {
            summary.required_failed += 1;
        }
    }
    for index in plan.order {
        let preload = &native_preloads[index];
        if let Some(dependency) = dependency_not_ready(&preload.dependencies, &ready) {
            record_dependency_failure(
                preload,
                "mod_preload",
                format!("required dependency {dependency} did not load successfully"),
            );
            summary.failed += 1;
            if preload.required {
                summary.required_failed += 1;
            }
            continue;
        }
        summary.attempted += 1;
        let report = unsafe { load_and_verify_native(preload, "mod_preload", true) };
        match report.state {
            NativeLoadState::Verified | NativeLoadState::AlreadyVerified => {
                ready.insert(preload.id.to_ascii_lowercase());
                ready.insert(preload.name.to_ascii_lowercase());
                summary.verified += 1;
                if report.notify_success {
                    summary.success_notifications += 1;
                }
            }
            NativeLoadState::Failed => {
                summary.failed += 1;
                if report.required {
                    summary.required_failed += 1;
                }
            }
        }
        apply_native_diagnostics(preload, &report);
        record_native_report(report);
    }

    let _ = NATIVE_PRELOAD_SUMMARY.set(summary);
    logging::write_bootstrap_marker(&format!(
        "native-load summary phase=dllmain discovered={} attempted={} verified={} failed={} required_failed={}",
        summary.discovered,
        summary.attempted,
        summary.verified,
        summary.failed,
        summary.required_failed,
    ));
    summary
}

fn package_display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "<unknown-package>".to_string())
}

/// Never confuse a BLoader-owned Mod with an external runtime/bootstrap or
/// LeviLamina-owned addon, even when the manifest type is forged.
fn is_reserved_runtime_dll(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["xgameruntime.dll", "preloader.dll", "levilamina.dll", "bedrockscenecapture.dll"]
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
        })
}

/// Manifest entries cannot escape a single BLoader Mod package, including by
/// ../ traversal, absolute paths, Win32 device prefixes, or directory links.
#[cfg(test)]
fn checked_mod_entry(package_dir: &Path, entry: &str) -> Option<PathBuf> {
    let root = package_dir.parent()?.canonicalize().ok()?;
    checked_entry_in_root(&root, package_dir, entry).ok()
}

#[derive(Debug)]
enum EntryIssue {
    Invalid,
    Missing,
    Inaccessible,
}

impl EntryIssue {
    fn detail(&self) -> &'static str {
        match self {
            Self::Invalid => {
                "expected a regular .dll inside this Mod directory; absolute paths, traversal and symlink escapes are forbidden"
            }
            Self::Missing => {
                "the entry DLL named by the manifest was not found; restore it from this Mod's original package"
            }
            Self::Inaccessible => {
                "cannot read the entry path; check local file access and the installation layout"
            }
        }
    }
}

fn checked_entry_in_root(
    root: &Path,
    package_dir: &Path,
    entry: &str,
) -> Result<PathBuf, EntryIssue> {
    let relative = Path::new(entry);
    if entry.is_empty()
        || relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(EntryIssue::Invalid);
    }
    let dir = package_dir
        .canonicalize()
        .map_err(|_| EntryIssue::Inaccessible)?;
    if !dir.starts_with(root) {
        return Err(EntryIssue::Invalid);
    }
    let dll = package_dir.join(relative).canonicalize().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            EntryIssue::Missing
        } else {
            EntryIssue::Inaccessible
        }
    })?;
    if !dll.starts_with(&dir) || !is_dll_path(&dll) {
        return Err(EntryIssue::Invalid);
    }
    Ok(dll)
}

fn diagnostics_identity(preload: &PreloadMod) -> mod_diagnostics::ModIdentity {
    mod_diagnostics::register_discovered(
        preload.id.clone(),
        preload.name.clone(),
        preload.version.clone(),
        preload.kind.clone(),
        &preload.dll_path,
        preload.log_aliases.clone(),
    )
}

fn ready_mod_ids() -> HashSet<String> {
    mod_diagnostics::ready_ids()
}

fn dependency_not_ready<'a>(
    dependencies: &'a [String],
    ready: &HashSet<String>,
) -> Option<&'a str> {
    dependencies
        .iter()
        .find(|dep| !ready.contains(&dep.trim().to_ascii_lowercase()))
        .map(String::as_str)
}

fn plan_preload_mods(mods: &[PreloadMod], ready: &HashSet<String>) -> registry::LoadPlan {
    let nodes = mods.iter()
        .map(|item| registry::ModNode {
            id: &item.id,
            dependencies: &item.dependencies,
        })
        .collect::<Vec<_>>();
    registry::plan_mods(&nodes, ready)
}

fn record_dependency_failure(preload: &PreloadMod, phase: &str, reason: String) {
    let report = NativeLoadReport::new(
        preload.name.clone(),
        phase,
        &preload.dll_path,
        preload.required,
        false,
    )
    .failed("dependency_graph", reason);
    logging::scoped_error_message(
        "native-loader",
        &format!(
            "MOD_DEPENDENCY_FAILURE | phase={} name={} reason={}",
            phase, report.name, report.detail,
        ),
    );
    apply_native_diagnostics(preload, &report);
    record_native_report(report);
}

fn apply_native_diagnostics(preload: &PreloadMod, report: &NativeLoadReport) {
    let identity = diagnostics_identity(preload);
    match report.state {
        NativeLoadState::Verified | NativeLoadState::AlreadyVerified => {
            let module = report
                .module_handle
                .as_deref()
                .and_then(|value| value.strip_prefix("0x"))
                .and_then(|value| usize::from_str_radix(value, 16).ok())
                .unwrap_or(0);
            if module != 0 {
                mod_diagnostics::mark_loaded(&identity, module, &report.phase);
            } else {
                mod_diagnostics::record_lifecycle(
                    &identity,
                    "load_verified",
                    &format!("phase={} handle=unavailable", report.phase),
                );
            }
        }
        NativeLoadState::Failed => {
            mod_diagnostics::mark_failed(
                &identity,
                &report.phase,
                &format!("stage={} detail={}", report.stage, report.detail),
            );
        }
    }
}

unsafe fn load_and_verify_native(
    preload: &PreloadMod,
    phase: &str,
    prefer_load_library_a: bool,
) -> NativeLoadReport {
    let started = Instant::now();
    let expected_path = canonical_or_original(&preload.dll_path);
    let mut report = NativeLoadReport::new(
        preload.name.clone(),
        phase,
        &expected_path,
        preload.required,
        preload.notify_success,
    );
    if !is_dll_path(&expected_path) {
        return report.fail(
            "entry_validation",
            "DLL entry does not exist, is not a file, or does not end with .dll",
            started,
        );
    }

    logging::write_bootstrap_marker(&format!(
        "native-load begin phase={phase} name={} required={} path={}",
        preload.name,
        preload.required,
        expected_path.display(),
    ));
    let preferred_api = if prefer_load_library_a {
        "LoadLibraryA"
    } else {
        "LoadLibraryW"
    };
    let preexisting = module_by_base_name(&expected_path);
    let (module, loader_api) = if let Some(module) = preexisting {
        (module, "GetModuleHandleW")
    } else {
        let identity = diagnostics_identity(preload);
        mod_diagnostics::mark_loading(&identity, phase);
        let load = {
            let _scope = mod_diagnostics::enter_scope(&identity, format!("LoadLibrary:{phase}"));
            mod_diagnostics::record_lifecycle(
                &identity,
                "native_entry_call",
                &format!("phase={phase} api_preference={preferred_api}"),
            );
            unsafe {
                native_stdio::capture_library_load(&identity, phase, || {
                    load_native_library(&expected_path, prefer_load_library_a)
                })
            }
        };
        // Preserve the newly loaded Runtime's own exception filter.
        match load {
            Ok(result) => result,
            Err((api, detail)) => {
                report.loader_api = Some(api.into());
                return report.fail("load_library", detail, started);
            }
        }
    };

    report.loader_api = Some(loader_api.into());
    report.module_handle = Some(format!("0x{:X}", module.0 as usize));
    let loaded_path = crate::platform::utils::get_module_path(module.0 as usize);
    if loaded_path.as_os_str().is_empty() {
        return report.fail(
            "module_path_query",
            "LoadLibrary returned a module handle but GetModuleFileNameW could not resolve it",
            started,
        );
    }
    let resolved_path = canonical_or_original(&loaded_path);
    report.resolved_path = Some(resolved_path.display().to_string());
    if !paths_equivalent(&expected_path, &resolved_path) {
        let (stage, detail) = if preexisting.is_some() {
            (
                "preexisting_module_collision",
                "a different DLL with the same base name was already loaded before BLoader; the requested proxy cannot become the active runtime",
            )
        } else {
            (
                "module_path_verification",
                "LoadLibrary returned a different module path; probable same-name module collision",
            )
        };
        return report.fail(stage, detail, started);
    }

    // A loaded file is not a proof of the requested verification contract.
    // Another descriptor can specify more exports or a module that is absent.
    for export in &preload.verify_exports {
        let Ok(name) = CString::new(export.as_bytes()) else {
            return report.fail(
                "export_verification",
                format!("export name contains an embedded NUL: {export}"),
                started,
            );
        };
        if unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }.is_none() {
            return report.fail(
                "export_verification",
                format!("required export is missing: {export}"),
                started,
            );
        }
        report.verified_exports.push(export.clone());
    }

    for module_name in &preload.verify_modules {
        let wide = wide_null(std::ffi::OsStr::new(module_name.as_str()));
        let Ok(dependency) = (unsafe { GetModuleHandleW(PCWSTR(wide.as_ptr())) }) else {
            return report.fail(
                "dependency_verification",
                format!("required module is not loaded: {module_name}"),
                started,
            );
        };
        let dependency_path = crate::platform::utils::get_module_path(dependency.0 as usize);
        report
            .verified_modules
            .push(format!("{module_name}={}", dependency_path.display()));
    }

    (report.state, report.stage) = if preexisting.is_some() {
        (
            NativeLoadState::AlreadyVerified,
            "already_loaded_verified".into(),
        )
    } else {
        (NativeLoadState::Verified, "verified".into())
    };
    report.detail =
        "DllMain returned successfully; module path, exports, and dependency modules were verified"
            .into();
    report.elapsed_ms = started.elapsed().as_millis();
    report
}

unsafe fn load_native_library(
    path: &Path,
    prefer_load_library_a: bool,
) -> Result<(HMODULE, &'static str), (&'static str, String)> {
    let path_text = path.to_string_lossy();
    if prefer_load_library_a && path_text.is_ascii() {
        let path_ansi = CString::new(path_text.as_bytes())
            .map_err(|_| ("LoadLibraryA", "path contains an embedded NUL".to_string()))?;
        return unsafe { LoadLibraryA(PCSTR(path_ansi.as_ptr().cast())) }
            .map(|module| (module, "LoadLibraryA"))
            .map_err(|error| {
                (
                    "LoadLibraryA",
                    crate::platform::utils::library_load_error("LoadLibraryA", &error, path),
                )
            });
    }

    if prefer_load_library_a && !path_text.is_ascii() {
        logging::write_bootstrap_marker(&format!(
            "native-load api_fallback requested=LoadLibraryA actual=LoadLibraryW reason=non_ascii_path path={}",
            path.display()
        ));
    }
    let wide = wide_null(path.as_os_str());
    unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }
        .map(|module| (module, "LoadLibraryW"))
        .map_err(|error| {
            (
                "LoadLibraryW",
                crate::platform::utils::library_load_error("LoadLibraryW", &error, path),
            )
        })
}

fn module_by_base_name(path: &Path) -> Option<HMODULE> {
    let file_name = path.file_name()?;
    let wide = wide_null(file_name);
    unsafe { GetModuleHandleW(PCWSTR(wide.as_ptr())).ok() }
}

pub fn verified_native_module_path(module_name: &str) -> Option<PathBuf> {
    let wide = wide_null(std::ffi::OsStr::new(module_name));
    let module = unsafe { GetModuleHandleW(PCWSTR(wide.as_ptr())).ok()? };
    let path = crate::platform::utils::get_module_path(module.0 as usize);
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(canonical_or_original(&path))
}

fn wide_null(value: &std::ffi::OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn canonical_or_original(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn paths_equivalent(left: &Path, right: &Path) -> bool {
    left == right || dll_key(left) == dll_key(right)
}

fn record_native_report(report: NativeLoadReport) {
    let state = match report.state {
        NativeLoadState::Verified => "verified",
        NativeLoadState::Failed => "failed",
        NativeLoadState::AlreadyVerified => "already_verified",
    };
    logging::write_bootstrap_marker(&format!(
        "native-load result phase={} state={} stage={} name={} required={} handle={} expected={} resolved={} detail={}",
        report.phase,
        state,
        report.stage,
        report.name,
        report.required,
        report.module_handle.as_deref().unwrap_or("none"),
        report.expected_path,
        report.resolved_path.as_deref().unwrap_or("none"),
        report.detail,
    ));
    if let Some(reports) = NATIVE_LOAD_REPORTS
        .get_or_init(|| Mutex::new(Some(Vec::new())))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_mut()
    {
        // Once startup notifications are prepared, all later results keep
        // their logs/diagnostics but do not retain a duplicate report.
        reports.push(report);
    }
}

pub fn publish_native_preload_reports() -> (NativePreloadSummary, Option<String>, Option<String>) {
    let summary = NATIVE_PRELOAD_SUMMARY.get().copied().unwrap_or_default();
    let reports = NATIVE_LOAD_REPORTS
        .get_or_init(|| Mutex::new(Some(Vec::new())))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .unwrap_or_default();

    let debug = logging::debug_enabled();
    for report in &reports {
        let failed = matches!(report.state, NativeLoadState::Failed);
        if !failed && !debug {
            continue;
        }
        let status = if failed { "LOAD_FAILURE" } else { "LOAD_SUCCESS" };
        let message = format!(
            "{status} | state={:?} stage={} name={} required={} api={} handle={} expected={} resolved={} exports=[{}] modules=[{}] elapsed={} ms detail={}",
            report.state,
            report.stage,
            report.name,
            report.required,
            report.loader_api.as_deref().unwrap_or("none"),
            report.module_handle.as_deref().unwrap_or("none"),
            report.expected_path,
            report.resolved_path.as_deref().unwrap_or("none"),
            report.verified_exports.join(","),
            report.verified_modules.join(","),
            report.elapsed_ms,
            report.detail,
        );
        if failed {
            logging::scoped_error_message("native-loader", &message);
        } else {
            logging::scoped_debug_message("native-loader", &message);
        }
    }

    logging::scoped_info_message(
        "native-loader",
        &format!(
            "Startup preloads | discovered={} | attempted={} | verified={} | failed={} | required_failed={}",
            summary.discovered,
            summary.attempted,
            summary.verified,
            summary.failed,
            summary.required_failed,
        ),
    );
    (
        summary,
        required_native_failure_message(&reports),
        native_success_notification_message(&reports),
    )
}

fn required_native_failure_message(reports: &[NativeLoadReport]) -> Option<String> {
    let mut failures = reports
        .iter()
        .filter(|report| report.required && matches!(report.state, NativeLoadState::Failed))
        .peekable();
    if failures.peek().is_none() {
        return None;
    }

    let mut lines = vec![
        "One or more required native modules failed to load or verify.".to_string(),
        "The game may continue, but the requested runtime/mod functionality is not active.".to_string(),
        String::new(),
    ];
    for report in failures.take(8) {
        lines.push(format!(
            "- {}: {} ({})",
            report.name, report.detail, report.stage
        ));
    }
    if file_io_policy::writes_allowed() {
        lines.push(String::new());
        lines.push("See logs\\latest.log for details.".to_string());
    }
    Some(lines.join("\n"))
}

fn native_success_notification_message(reports: &[NativeLoadReport]) -> Option<String> {
    let mut successes = reports
        .iter()
        .filter(|report| {
            report.notify_success
                && matches!(
                    report.state,
                    NativeLoadState::Verified | NativeLoadState::AlreadyVerified
                )
        })
        .peekable();
    if successes.peek().is_none() {
        return None;
    }

    let mut lines = vec!["Native module loading verified successfully:".to_string(), String::new()];
    for report in successes.take(8) {
        lines.push(format!(
            "- {}: {} | {}",
            report.name,
            report.resolved_path.as_deref().unwrap_or(&report.expected_path),
            report.module_handle.as_deref().unwrap_or("handle unavailable")
        ));
    }
    Some(lines.join("\n"))
}

/// Schedule ordinary BLoader native mods after the Minecraft OEP release.
/// The separate mod-preload phase has already run on the gated startup thread.
pub unsafe fn load_mods(game_dir: &Path) {
    let mods_dir = ensure_mods_dir(game_dir);
    let shared_dir = game_dir.join("mods");
    // Only mod-preload discovery is required to block the original entry
    // point. The ready-worker may inspect post-OEP descriptors immediately,
    // but no ordinary DLL is loaded until its existing readiness gate opens.
    if let Err(error) = thread::Builder::new()
        .name("bloader-hot-mod-loader".to_string())
        .spawn(move || {
            let mut discovered = discover_mods(&mods_dir, false);
            discovered.hot.extend(discover_mods(&shared_dir, true).hot);
            load_ready_mods(discovered.hot);
        })
    {
        logging::scoped_error_message("native-loader", &format!(
            "Failed to start the post-OEP Mod discovery worker: {error}",
        ));
    }
}

fn bloader_mods_dir(game_dir: &Path) -> PathBuf {
    game_dir.join("BLoader").join("mods")
}

fn ensure_mods_dir(game_dir: &Path) -> PathBuf {
    let mods_dir = bloader_mods_dir(game_dir);
    if !mods_dir.exists() {
        if file_io_policy::writes_allowed() {
            let _ = fs::create_dir_all(&mods_dir);
            logging::warn_message("Mods directory created, no mods loaded.");
        } else {
            logging::info_message(
                "Legacy UWP read-only mode: mods directory is absent and will not be created.",
            );
        }
    }
    mods_dir
}

/// Shared discovery policy. The two phases still rescan the directory so
/// changes published by a loader before OEP are visible after OEP.
fn discover(
    mods_dir: &Path,
    shared: bool,
    premain: bool,
    mut accept: impl FnMut(ModManifest, PathBuf),
) -> (usize, usize) {
    let Ok(entries) = fs::read_dir(mods_dir) else {
        return (0, 0);
    };
    let root = mods_dir.canonicalize().ok();
    let (mut failures, mut required_failures) = (0, 0);
    for entry in entries.flatten() {
        let path = entry.path();
        // Win32 directory entries already carry the file type. Resolve
        // reparse/unknown types as the old is_dir check did.
        let is_dir = match entry.file_type() {
            Ok(ty) if ty.is_dir() => true,
            Ok(ty) if ty.is_file() => false,
            _ => path.is_dir(),
        };
        if !is_dir {
            if !premain && !shared && is_dll_path(&path) {
                logging::scoped_warn_message(
                    "native-loader",
                    &format!(
                        "SKIP_UNMANIFESTED_DLL | path={} | explicit BLoader manifest required; files unchanged",
                        path.display()
                    ),
                );
            }
            continue;
        }
        let Some(descriptor) = packaged_manifest_path(&path, shared) else {
            continue;
        };
        let manifest = match fs::read_to_string(&descriptor) {
            Ok(text) => {
                parse_manifest_json(&text).map_err(|e| ("manifest_parse", "parse", e.to_string()))
            }
            Err(e) => Err(("manifest_read", "open", e.to_string())),
        };
        let manifest = match manifest {
            Ok(manifest) => manifest,
            Err((stage, verb, error)) => {
                failures += 1;
                if premain {
                    record_native_report(
                        NativeLoadReport::new(
                            package_display_name(&path),
                            "mod_preload",
                            &descriptor,
                            false,
                            false,
                        )
                        .failed(stage, error),
                    );
                } else {
                    logging::warn_message(&format!(
                        "Failed to {verb} manifest: {}",
                        descriptor.display()
                    ));
                }
                continue;
            }
        };
        let mod_type = manifest.mod_type.as_str();
        if premain && mod_type != MOD_TYPE_MOD_PRELOAD {
            continue;
        }
        if !matches!(
            mod_type,
            MOD_TYPE_MOD_PRELOAD | MOD_TYPE_MOD_NATIVE | MOD_TYPE_HOT_NATIVE | MOD_TYPE_HOT_INJECT
        ) {
            let detail = format!(
                "SKIP_FOREIGN_MOD_TYPE | name={} type={mod_type} | BLoader types=mod-preload|mod-native|hot-native|hot-inject",
                manifest.name
            );
            if shared {
                logging::scoped_debug_message("native-loader", &detail);
            } else {
                logging::scoped_warn_message("native-loader", &detail);
            }
            continue;
        }
        let dll = match root
            .as_ref()
            .ok_or(EntryIssue::Inaccessible)
            .and_then(|root| checked_entry_in_root(root, &path, &manifest.entry))
        {
            Ok(dll) => dll,
            Err(issue) => {
                let detail = issue.detail();
                if premain {
                    // A successfully parsed preload manifest can authoritatively
                    // report its requested entry (unlike an indirect import).
                    let report = NativeLoadReport::new(
                        manifest.name.clone(),
                        "mod_preload",
                        &path,
                        manifest.required,
                        false,
                    )
                    .failed(
                        "entry_validation",
                        format!("entry={} | {detail}", manifest.entry),
                    );
                    record_native_report(report);
                    failures += 1;
                    required_failures += usize::from(manifest.required);
                } else {
                    logging::scoped_error_message(
                        "native-loader",
                        &format!(
                            "SKIP_INVALID_MOD_ENTRY | name={} entry={} | {detail}",
                            manifest.name, manifest.entry
                        ),
                    );
                }
                continue;
            }
        };
        if is_reserved_runtime_dll(&dll) {
            if premain {
                logging::write_bootstrap_marker(&format!(
                    "native-load skipped phase=dllmain reason=system_runtime_owned_by_host path={}",
                    dll.display()
                ));
            } else {
                logging::scoped_info_message(
                    "native-loader",
                    &format!(
                        "SKIP_RESERVED_RUNTIME | BLoader does not load system runtime DLLs | path={}",
                        dll.display()
                    ),
                );
            }
            continue;
        }
        let package_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if [package_name, &manifest.name]
            .into_iter()
            .any(crate::cosmetics::should_suppress_native_mod)
        {
            if premain {
                logging::write_bootstrap_marker(&format!(
                    "native-load skipped phase=dllmain reason=cosmetics_builtin_suppressed name={}",
                    manifest.name
                ));
            } else {
                logging::scoped_info_message(
                    "native-loader",
                    &format!(
                        "SKIP_COSMETICS_BUILTIN | built-in cosmetics owns the WinHTTP overlay | name={}",
                        manifest.name
                    ),
                );
            }
            continue;
        }
        // Preloads are checked above for diagnostics but not scheduled post-OEP.
        if premain || mod_type != MOD_TYPE_MOD_PRELOAD {
            accept(manifest, dll);
        }
    }
    (failures, required_failures)
}

fn discover_mods(mods_dir: &Path, shared: bool) -> DiscoveredMods {
    let mut discovered = DiscoveredMods::default();
    discover(mods_dir, shared, false, |manifest, dll| {
        let (ready_level, delay) = if manifest.mod_type == MOD_TYPE_MOD_NATIVE {
            (ReadyLevel::Process, 0)
        } else {
            (
                resolve_hot_ready_level(&manifest),
                manifest
                    .inject_delay_ms
                    .unwrap_or(HOT_INJECT_DEFAULT_DELAY_MS),
            )
        };
        if let Some(frames) = manifest.inject_min_frames {
            logging::scoped_warn_message(
                "runtime-ready",
                &format!(
                    "mod={} ignored inject_min_frames={frames} readiness={} graphics_hooks=disabled",
                    manifest.name,
                    ready_level.as_str()
                ),
            );
        }
        discovered.hot.push(HotMod {
            native: PreloadMod::from_manifest(manifest, dll),
            inject_delay_ms: delay,
            ready_level,
        });
    });
    discovered
}

fn resolve_hot_ready_level(manifest: &ModManifest) -> ReadyLevel {
    let default = if manifest.mod_type == MOD_TYPE_HOT_NATIVE {
        ReadyLevel::Window
    } else {
        ReadyLevel::StableWindow
    };

    let Some(configured) = manifest.inject_ready.as_deref() else {
        return default;
    };

    if let Some(level) = ReadyLevel::from_manifest(configured) {
        return level;
    }

    logging::scoped_warn_message(
        "runtime-ready",
        &format!(
            "mod={} invalid inject_ready={} fallback={} supported=process|window|stable-window",
            manifest.name,
            configured,
            default.as_str()
        ),
    );
    default
}

fn parse_manifest_json(text: &str) -> Result<ModManifest, serde_json::Error> {
    match serde_json::from_str(text) {
        Ok(manifest) => Ok(manifest),
        Err(_) => serde_json::from_str::<ManifestBundle>(text).map(|bundle| bundle.manifest),
    }
}

fn load_ready_mods(mut hot_mods: Vec<HotMod>) {
    if hot_mods.is_empty() {
        logging::debug_message("No additional BLoader-owned post-OEP mods; external loader modules are not counted.");
        return;
    }
    hot_mods.sort_by(|a, b| {
        a.inject_delay_ms
            .cmp(&b.inject_delay_ms)
            .then_with(|| a.ready_level.cmp(&b.ready_level))
            .then_with(|| a.native.name.cmp(&b.native.name))
    });
    let mut ready = ready_mod_ids();
    let nodes = hot_mods
        .iter()
        .map(|item| registry::ModNode {
            id: &item.native.id,
            dependencies: &item.native.dependencies,
        })
        .collect::<Vec<_>>();
    let plan = registry::plan_mods(&nodes, &ready);
    logging::scoped_info_message(
        "runtime-ready",
        &format!("hot Mod queue={} dependency_ordered=true", hot_mods.len()),
    );
    for (index, reason) in plan.rejected {
        let mod_phase = if hot_mods[index].native.kind == MOD_TYPE_MOD_NATIVE {
            "mod_native"
        } else {
            "hot_inject"
        };
        record_dependency_failure(&hot_mods[index].native, mod_phase, reason);
    }
    for index in plan.order {
        let hot_mod = &hot_mods[index];
        let native_mod = &hot_mod.native;
        let mod_phase = if native_mod.kind == MOD_TYPE_MOD_NATIVE {
            "mod_native"
        } else {
            "hot_inject"
        };
        if let Some(dependency) = dependency_not_ready(&native_mod.dependencies, &ready) {
            record_dependency_failure(
                native_mod,
                mod_phase,
                format!("required dependency {dependency} did not load successfully"),
            );
            continue;
        }

        let readiness_reached =
            runtime_ready::wait_for(hot_mod.ready_level, HOT_INJECT_WAIT_TIMEOUT);
        if !readiness_reached {
            record_dependency_failure(
                native_mod,
                mod_phase,
                format!(
                    "runtime readiness {} timed out; refusing unsafe load",
                    hot_mod.ready_level.as_str()
                ),
            );
            continue;
        }
        runtime_ready::wait_until_oep_delay(hot_mod.inject_delay_ms);
        logging::info_message(&format!(
            "Loading {} Mod: {} <{}> readiness={} delay_from_oep={}ms",
            if native_mod.kind == MOD_TYPE_MOD_NATIVE {
                "Native"
            } else {
                "Delayed"
            },
            native_mod.name,
            native_mod
                .dll_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            hot_mod.ready_level.as_str(),
            hot_mod.inject_delay_ms,
        ));
        if unsafe { load_library(native_mod, mod_phase, false) } {
            ready.insert(native_mod.id.to_ascii_lowercase());
            ready.insert(native_mod.name.to_ascii_lowercase());
        }
    }
}

fn is_dll_path(path: &Path) -> bool {
    // Reject other package resources before a file-system metadata lookup.
    // An accepted .dll must still be a file, as before.
    path.extension()
        .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case("dll"))
        == Some(true)
        && path.is_file()
}

fn dll_key(path: &Path) -> String {
    match path.canonicalize() {
        Ok(path) => path.to_string_lossy().to_lowercase(),
        Err(_) => path.to_string_lossy().to_lowercase(),
    }
}

unsafe fn load_library(preload: &PreloadMod, phase: &str, silent_success: bool) -> bool {
    let report = unsafe { load_and_verify_native(preload, phase, false) };
    let success = matches!(
        report.state,
        NativeLoadState::Verified | NativeLoadState::AlreadyVerified
    );

    if success {
        if !silent_success && logging::debug_enabled() {
            logging::scoped_debug_message(
                "native-loader",
                &format!(
                    "LOAD_SUCCESS | phase={} name={} handle={} resolved={} stage={}",
                    report.phase,
                    report.name,
                    report.module_handle.as_deref().unwrap_or("none"),
                    report.resolved_path.as_deref().unwrap_or("none"),
                    report.stage,
                ),
            );
        }
    } else {
        logging::scoped_error_message(
            "native-loader",
            &format!(
                "LOAD_FAILURE | phase={} name={} expected={} resolved={} stage={} detail={}",
                report.phase,
                report.name,
                report.expected_path,
                report.resolved_path.as_deref().unwrap_or("none"),
                report.stage,
                report.detail,
            ),
        );
    }

    let visible_title;
    let visible_message;
    if !success && report.required {
        visible_title = Some("BLoader Required Native Module Failed");
        visible_message = Some(format!(
            "Required native module '{}' failed during {}.\n\nStage: {}\nReason: {}\nExpected: {}\nResolved: {}{}",
            report.name,
            report.phase,
            report.stage,
            report.detail,
            report.expected_path,
            report.resolved_path.as_deref().unwrap_or("not loaded"),
            if file_io_policy::writes_allowed() {
                "\n\nSee logs\\latest.log."
            } else {
                ""
            },
        ));
    } else if success && report.notify_success {
        visible_title = Some("BLoader Native Module Loaded");
        visible_message = Some(format!(
            "Native module '{}' was loaded and verified successfully.\n\nPhase: {}\nPath: {}\nHandle: {}",
            report.name,
            report.phase,
            report.resolved_path.as_deref().unwrap_or(&report.expected_path),
            report.module_handle.as_deref().unwrap_or("unavailable"),
        ));
    } else {
        visible_title = None;
        visible_message = None;
    }

    apply_native_diagnostics(preload, &report);
    record_native_report(report);

    if let (Some(title), Some(message)) = (visible_title, visible_message) {
        let title = title.to_string();
        let _ = thread::Builder::new()
            .name("bloader-native-load-notice".to_string())
            .spawn(move || {
                if success {
                    crate::platform::error_dialog::show_native_load_success(
                        &title,
                        &message,
                    );
                } else {
                    crate::platform::error_dialog::show_native_load_error(
                        &title,
                        &message,
                    );
                }
            });
    }

    success
}

#[cfg(test)]
mod tests {
    use super::{
        bloader_mods_dir, checked_mod_entry, is_reserved_runtime_dll,
        packaged_manifest_path, parse_manifest_json, resolve_hot_ready_level, MOD_TYPE_MOD_NATIVE,
        MOD_TYPE_MOD_PRELOAD,
    };

    #[test]
    #[ignore = "requires fresh Windows fixture process and locally built inert DLLs"]
    fn windows_fixture_checks_real_dependencies_and_reverification() {
        use super::*;
        let dir = PathBuf::from(std::env::var_os("BLOADER_NATIVE_TEST_FIXTURES").unwrap());
        let entry = |relative: &str, wanted: &str| {
            let json = serde_json::json!({
                "name": "BlFixture", "entry": relative, "type": "mod-preload",
                "verify_exports": [wanted],
            });
            PreloadMod::from_manifest(
                parse_manifest_json(&json.to_string()).unwrap(),
                dir.join(relative),
            )
        };
        let load = |relative: &str, wanted: &str| unsafe {
            load_and_verify_native(&entry(relative, wanted), "fixture", false)
        };
        let good = load("fixture-native.dll", "bl_test_healthy");
        assert_eq!(good.stage, "verified");
        assert!(good.module_handle.is_some());
        let again = load("fixture-native.dll", "bl_test_healthy");
        assert_eq!(again.stage, "already_loaded_verified");
        assert_eq!(good.module_handle, again.module_handle);
        let invalid = load("fixture-native.dll", "bl_unused_export");
        assert_eq!(invalid.stage, "export_verification");
        assert!(invalid.detail.contains("bl_unused_export"));
        let collision = load(r"collision\fixture-native.dll", "bl_test_healthy");
        assert_eq!(collision.stage, "preexisting_module_collision");

        let missing = load("fixture-absent.dll", "bl_test_healthy");
        assert_eq!(missing.stage, "entry_validation");
        assert!(matches!(
            checked_entry_in_root(&dir.canonicalize().unwrap(), &dir, "fixture-absent.dll"),
            Err(EntryIssue::Missing)
        ));
        let x86 = load("fixture32.dll", "bl_fixture_dependency");
        assert_eq!(x86.stage, "load_library");
        assert!(x86.detail.contains("0x014C"), "{}", x86.detail);

        let absent_dep = load("fixture-with-dep.dll", "bl_test_healthy");
        assert_eq!(absent_dep.stage, "load_library");
        assert!(
            absent_dep
                .detail
                .contains("An indirect dependency may be absent"),
            "{}",
            absent_dep.detail
        );
        assert!(
            !absent_dep
                .detail
                .contains("bl_fixture_missing_dependency.dll")
        );
        let dep = dir
            .join("vendor-deps")
            .join("bl_fixture_missing_dependency.dll");
        let wide = wide_null(dep.as_os_str());
        unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }.expect("known local inert dependency");
        let restored = load("fixture-with-dep.dll", "bl_test_healthy");
        assert_eq!(restored.stage, "verified", "{}", restored.detail);
    }
    use crate::bootstrap::runtime_ready::ReadyLevel;

    #[test]
    fn shared_mod_manifest_is_never_rewritten_or_implicitly_claimed() {
        let root = std::env::temp_dir().join(format!(
            "bloader-manifest-ownership-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let package = root.join("mods").join("raylith");
        std::fs::create_dir_all(&package).unwrap();
        let manifest = package.join("manifest.json");
        let original = br#"{"name":"raylith","entry":"raylith.dll","type":"mod-preload"}"#;
        std::fs::write(&manifest, original).unwrap();
        // Only the caller explicitly installing bloader.json may claim a
        // shared package. The native discovery process does not migrate it.
        assert!(packaged_manifest_path(&package, true).is_none());
        assert_eq!(std::fs::read(&manifest).unwrap(), original);
        let sidecar = package.join("bloader.json");
        std::fs::write(&sidecar, original).unwrap();
        assert_eq!(packaged_manifest_path(&package, true), Some(sidecar));
        assert_eq!(std::fs::read(&manifest).unwrap(), original);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bloader_mods_are_outside_levilamina_mod_root() {
        let root = std::path::Path::new("C:/Minecraft");
        assert_eq!(bloader_mods_dir(root), root.join("BLoader").join("mods"));
        assert_ne!(bloader_mods_dir(root), root.join("mods"));
    }

    #[test]
    fn rejects_foreign_runtime_modules() {
        assert!(is_reserved_runtime_dll(std::path::Path::new("LeviLamina.dll")));
        assert!(is_reserved_runtime_dll(std::path::Path::new("PreLoader.dll")));
        assert!(is_reserved_runtime_dll(std::path::Path::new("BedrockSceneCapture.dll")));
        assert!(!is_reserved_runtime_dll(std::path::Path::new("Example.dll")));
    }

    #[test]
    fn rejects_mod_entry_path_traversal() {
        let root = std::env::temp_dir().join(format!(
            "bloader-entry-test-{}", std::process::id()
        ));
        let package = root.join("Example");
        std::fs::create_dir_all(&package).unwrap();
        let allowed = package.join("example.dll");
        std::fs::write(&allowed, b"fake").unwrap();
        assert_eq!(checked_mod_entry(&package, "example.dll").as_deref(), Some(allowed.canonicalize().unwrap().as_path()));
        assert!(checked_mod_entry(&package, "../outside.dll").is_none());
        assert!(checked_mod_entry(&package, "C:\\Windows\\System32\\kernel32.dll").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn distinct_bloader_types_do_not_overlap_external_loaders() {
        assert_eq!(MOD_TYPE_MOD_NATIVE, "mod-native");
        assert_eq!(MOD_TYPE_MOD_PRELOAD, "mod-preload");
        assert_ne!(MOD_TYPE_MOD_NATIVE, "native");
        assert_ne!(MOD_TYPE_MOD_PRELOAD, "preload-native");
    }

    #[test]
    fn parses_native_load_verification_contract() {
        let manifest = parse_manifest_json(
            r#"{"name":"NativeProbe","entry":"native_probe.dll","type":"mod-native","required":true,"notify_success":true,"verify_exports":["ProbeInitialize"],"verify_modules":["kernel32.dll"]}"#,
        )
        .expect("native verification fields must parse");

        assert!(manifest.required);
        assert!(manifest.notify_success);
        assert_eq!(manifest.verify_exports, ["ProbeInitialize"]);
        assert_eq!(manifest.verify_modules, ["kernel32.dll"]);
    }

    #[test]
    fn hot_inject_defaults_to_stable_window_readiness() {
        let manifest = parse_manifest_json(
            r#"{"name":"HotProbe","entry":"probe.dll","type":"hot-inject"}"#,
        )
        .expect("hot manifest must parse");
        assert_eq!(resolve_hot_ready_level(&manifest), ReadyLevel::StableWindow);
    }

    #[test]
    fn hot_native_accepts_explicit_process_readiness() {
        let manifest = parse_manifest_json(
            r#"{"name":"HotProbe","entry":"probe.dll","type":"hot-native","inject_ready":"process"}"#,
        )
        .expect("hot manifest must parse");
        assert_eq!(resolve_hot_ready_level(&manifest), ReadyLevel::Process);
    }
}
