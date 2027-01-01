// src/lib.rs
#![allow(unsafe_op_in_unsafe_fn)]
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::panic::{self, PanicHookInfo};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};

use crate::platform::logging;

mod bootstrap;
mod config;
mod cosmetics;
mod fixes;
mod game;
mod network;
mod loader;
mod platform;
mod virtual_mods;

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    hinstance: HINSTANCE,
    call_reason: u32,
    reserved: *const c_void,
) -> i32 {
    match call_reason {
        DLL_PROCESS_ATTACH => {
            crate::bootstrap::startup_metrics::record_attach();
            crate::platform::utils::set_loader_module_handle(hinstance.0 as usize);
            crate::platform::utils::set_exe_cwd();
            crate::platform::logging::note_process_start();
            #[cfg(target_arch = "aarch64")]
            if crate::platform::runtime_environment::prime_detection().is_wine() {
                logging::write_bootstrap_marker("dllmain.unsupported reason=arm64-wine-unverified");
                return 0;
            }
            crate::platform::crash_report::install_early();

            let static_process_attach = !reserved.is_null();
            let gate_armed = crate::bootstrap::pre_main_gate::install_for_process_start(static_process_attach);
            crate::platform::logging::write_bootstrap_marker(&format!(
                "dllmain.premain-gate static_attach={} armed={} mode=inline-single-thread",
                static_process_attach, gate_armed
            ));

            let runtime_kind = crate::platform::runtime_environment::prime_detection();
            crate::platform::logging::write_bootstrap_marker(&format!(
                "runtime.environment.early kind={} wine={}",
                runtime_kind.as_str(), runtime_kind.is_wine(),
            ));
            crate::platform::logging::write_bootstrap_marker(&format!(
                "bloader.build version={} profile={} xuser_bridge=embedded protocol=1",
                crate::platform::build_info::VERSION,
                crate::platform::build_info::PROFILE,
            ));
            crate::platform::logging::write_bootstrap_marker(
                "dllmain.xuser_bridge.deferred target=premain-after-loader-lock",
            );

            if gate_armed {
                crate::platform::logging::write_bootstrap_marker(
                    "dllmain.bootstrap.deferred target=minecraft-startup-thread-oep",
                );
            } else if static_process_attach {
                crate::platform::logging::write_bootstrap_marker(
                    "dllmain.bootstrap.fatal reason=static-attach-premain-gate-unavailable",
                );
                return 0;
            } else {
                crate::platform::logging::write_bootstrap_marker(
                    "dllmain.bootstrap.fallback target=bloader-late-attach reason=no-static-oep-gate",
                );
                match thread::Builder::new()
                    .name("bloader-late-attach".to_string())
                    .spawn(run_bootstrap_late_attach)
                {
                    Ok(_) => logging::write_bootstrap_marker("bootstrap.late_attach.spawn.ok"),
                    Err(error) => logging::write_bootstrap_marker(&format!(
                        "bootstrap.late_attach.spawn.failed error={error}"
                    )),
                }
            }
        }
        // Process teardown can run after Rust TLS has been destroyed. Do not
        // format logs, lock a sink or initialize diagnostics under the loader lock.
        DLL_PROCESS_DETACH => {}
        _ => {}
    }
    1
}

pub(crate) fn run_bootstrap_on_startup_thread() -> bool {
    crate::platform::logging::write_bootstrap_marker(
        "bootstrap.inline.start execution=minecraft-startup-thread",
    );
    run_bootstrap_sequence("oep-gated-startup-thread")
}

fn run_bootstrap_late_attach() {
    crate::platform::logging::write_bootstrap_marker(
        "bootstrap.thread.start execution=late-attach-worker",
    );
    crate::bootstrap::runtime_ready::mark_oep_released("late-attach");
    if run_bootstrap_sequence("late-attach-worker") {
        crate::bootstrap::startup_metrics::finish(false);
    }
}

fn run_bootstrap_sequence(execution_mode: &'static str) -> bool {
    // Load the launch policy before any third-party DLL, including PreLoader.
    // The same immutable startup snapshot governs both OEP preloads and normal mods.
    let config = config::Config::load();
    crate::bootstrap::startup_metrics::enable_if_requested();
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.config.early_loaded disable_mod_loading={} cosmetics={}",
        config.disable_mod_loading, config.enable_cosmetics
    ));
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.xuser_bridge.premain.begin execution={execution_mode} loader_lock=released"
    ));
    crate::bootstrap::xuser_bridge::initialize_before_mods(&config);
    if execution_mode == "oep-gated-startup-thread" && config.enable_mc_bug_fix {
        crate::bootstrap::unpackaged::prepare(&config);
    }
    if !config.disable_mod_loading {
        crate::virtual_mods::initialize();
    }
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.xuser_bridge.premain.done execution={execution_mode} loader_lock=released"
    ));

    // A disabled mod chain must not hide the early diagnostic console.
    if config.enable_debug_console {
        unsafe {
            crate::platform::console::init_console_window_early();
            crate::platform::console::activate_console_logging();
        }
        crate::bootstrap::xuser_bridge::publish_pending_logs();
    }

    crate::platform::crash_report::set_capture_enabled(config.enable_crash_capture);
    crate::platform::crash_report::install();
    // Capture minimal first-chance evidence for game-owned access violations
    // before PreLoader installs the external crash filter. The observer never
    // intercepts exception dispatch, writes a dump or claims fault ownership.
    if config.enable_crash_capture {
        crate::platform::crash_report::enable_passive_game_exception_observer();
    } else {
        crate::platform::logging::write_bootstrap_marker(
            "crash_report.witness.skipped reason=config-disabled",
        );
    }

    // LeviLamina owns its own async logger and exception/crash hooks.
    // Avoid process-wide OutputDebugString interception when delegating to
    // PreLoader; standalone BLoader loading retains the compatibility hook.
    let game_dir = crate::platform::utils::get_exe_directory();
    let preloader_candidate = crate::bootstrap::preloader_proxy::discover(&game_dir);
    if preloader_candidate.is_none() {
        unsafe {
            crate::game::game_log::install();
        }
    } else {
        crate::platform::logging::write_bootstrap_marker(
            "bootstrap.game_log.delegated owner=PreLoader transport=live-console-capture",
        );
    }

    crate::bootstrap::startup_metrics::mark_preloads(true);
    let premain_result = panic::catch_unwind(|| unsafe {
        prepare_premain_preloads(execution_mode, &config, &game_dir, preloader_candidate)
    });
    crate::bootstrap::startup_metrics::mark_preloads(false);
    let (preloader_summary, loaded_summary) = match premain_result {
        Ok(summary) => summary,
        Err(panic_payload) => {
            let details = panic_payload_to_string(panic_payload.as_ref());
            crate::platform::logging::write_bootstrap_marker(&format!(
                "bootstrap.premain.panic execution={execution_mode} {details}"
            ));
            report_bootstrap_panic(&details, execution_mode);
            crate::bootstrap::startup_metrics::failed();
            return false;
        }
    };

    if let Err(panic_payload) = panic::catch_unwind(|| unsafe {
        bootstrap(preloader_summary, loaded_summary, execution_mode, config)
    }) {
        let details = panic_payload_to_string(panic_payload.as_ref());
        report_bootstrap_panic(&details, execution_mode);
        crate::bootstrap::startup_metrics::failed();
        return false;
    }

    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.sequence.complete execution={execution_mode}"
    ));
    true
}

unsafe fn prepare_premain_preloads(
    execution_mode: &str,
    config: &config::Config,
    game_dir: &std::path::Path,
    candidate: Option<crate::bootstrap::preloader_proxy::Candidate>,
) -> (
    crate::bootstrap::preloader_proxy::PreloaderProxySummary,
    crate::loader::NativePreloadSummary,
) {
    if config.disable_mod_loading {
        crate::platform::logging::write_bootstrap_marker(
            "bootstrap.mods.skipped phase=pre-main reason=disable_mod_loading",
        );
        return (
            crate::bootstrap::preloader_proxy::PreloaderProxySummary {
                discovered: 0,
                state: crate::bootstrap::preloader_proxy::PreloaderProxyState::NotFound,
            },
            crate::loader::NativePreloadSummary::default(),
        );
    }
    // The shared mods directory belongs to its original loader. Only explicit
    // bloader.json sidecars opt a package into BLoader; never rename another
    // loader's manifest.json during startup.
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.preloader.premain.begin phase={execution_mode}"
    ));

    let preloader_summary = crate::bootstrap::preloader_proxy::try_load(game_dir, candidate);
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.preloader.premain.done discovered={} state={:?} execution={execution_mode}",
        preloader_summary.discovered, preloader_summary.state,
    ));

    crate::virtual_mods::load_preloads(execution_mode);
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.native_preload.premain.begin execution={execution_mode}"
    ));
    // Two independent manifest namespaces: BLoader's own mod-preload DLLs
    // may live under BLoader/mods/ or share mods/ with a bloader.json
    // sidecar. PreLoader/LeviLamina remain sole owners of their DLLs; no
    // fallback loads their native/preload-native modules directly.
    let loaded_summary = crate::loader::load_mod_preloads_before_oep(game_dir);
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.native_preload.premain.done discovered={} attempted={} verified={} failed={} required_failed={} execution={execution_mode}",
        loaded_summary.discovered,
        loaded_summary.attempted,
        loaded_summary.verified,
        loaded_summary.failed,
        loaded_summary.required_failed,
    ));

    (preloader_summary, loaded_summary)
}

unsafe fn bootstrap(
    preloader_summary: crate::bootstrap::preloader_proxy::PreloaderProxySummary,
    loaded_summary: crate::loader::NativePreloadSummary,
    execution_mode: &'static str,
    config: config::Config,
) {
    let start_time = Instant::now();
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.begin execution={execution_mode}"
    ));

    config::ensure_config_watcher();
    config::Config::apply_update(&config);
    crate::platform::logging::write_bootstrap_marker("bootstrap.config.loaded");
    crate::platform::logging::init(&config.log_level);
    crate::platform::logging::write_bootstrap_marker("bootstrap.logging.ready");
    crate::platform::crash_report::spawn_external_logger(crate::platform::utils::loader_module_handle());
    crate::platform::i18n::init(&config);
    crate::platform::logging::write_bootstrap_marker("bootstrap.i18n.ready");

    logging::info_message(
        "Minecraft symbol subsystem: disabled (not compiled in lightweight build).",
    );

    if execution_mode == "oep-gated-startup-thread" {
        schedule_post_oep_runtime_io(
            config.enable_debug_console,
            preloader_summary.discovered > 0,
        );
    } else {
        if config.enable_debug_console {
            if preloader_summary.discovered > 0 {
                // A failed native runtime may still have CRT state or running
                // logger threads. Do not rebind stdio even on failure.
                unsafe {
                    crate::platform::console::init_console_window_early();
                    crate::platform::console::activate_console_logging();
                }
            } else {
                unsafe { crate::platform::console::init_console(); }
            }
            crate::platform::logging::write_bootstrap_marker("bootstrap.console.ready");
        }
        if preloader_summary.discovered == 0 {
            crate::platform::native_stdio::install_process_capture();
        }
    }

    crate::platform::native_stdio::flush_pending();
    if preloader_summary.discovered == 0 {
        unsafe { crate::game::game_log::install(); }
    }
    crate::bootstrap::xuser_bridge::publish_pending_logs();
    setup_panic_hook();
    crate::platform::runtime_environment::log_summary();

    const PKG_NAME: &str = crate::platform::build_info::NAME;
    const VERSION: &str = crate::platform::build_info::VERSION;
    let application_path = crate::platform::utils::get_exe_path();
    let application_name = application_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<unknown>");
    let application_version = crate::platform::file_io_policy::host_version().unwrap_or("unknown");

    let current_locale = crate::platform::i18n::current_locale();
    logging::startup_banner(
        PKG_NAME, VERSION, application_name, application_version, &current_locale,
    );
    logging::info_message(&format!(
        "Host application: {} v{}",
        application_name, application_version
    ));
    logging::info_message(&format!("Path: {}", application_path.display()));
    logging::info_message(
        "Runtime profile: lightweight (panel=off, ArcUI=not-compiled, symbols=not-compiled, i18n=embedded)",
    );
    logging::scoped_info_message(
        "bootstrap",
        &format!("Immediate startup execution mode: {execution_mode}"),
    );

    match preloader_summary.state {
        crate::bootstrap::preloader_proxy::PreloaderProxyState::Loaded => logging::scoped_info_message(
            "preloader",
            "PreLoader and its delegated preload chain completed synchronously before Minecraft OEP execution.",
        ),
        crate::bootstrap::preloader_proxy::PreloaderProxyState::Failed => logging::scoped_warn_message(
            "preloader",
            "Priority PreLoader initialization failed; native runtime chain was NOT retried. Check the first LoadLibraryW error.",
        ),
        crate::bootstrap::preloader_proxy::PreloaderProxyState::NotFound => logging::scoped_debug_message(
            "preloader",
            "No type=preload PreLoader.dll package was found; legacy native preloads were handled before Minecraft OEP execution.",
        ),
    }

    logging::scoped_info_message(
        "premain-gate",
        &format!(
            "Critical preload phase completed before Minecraft main | execution={} native_discovered={} attempted={} verified={} failed={} required_failed={}",
            execution_mode,
            loaded_summary.discovered,
            loaded_summary.attempted,
            loaded_summary.verified,
            loaded_summary.failed,
            loaded_summary.required_failed,
        ),
    );

    let game_dir = crate::platform::utils::get_exe_directory();
    // Pin the physical log directory before any custom file paths are hooked.
    let startup_logs = if crate::platform::file_io_policy::writes_allowed() {
        game_dir.canonicalize().ok().map(|path| path.join("logs"))
    } else {
        None
    };
    crate::game::launch_info::install(&game_dir);
    let (native_preload_summary, native_load_failure_message, native_load_success_message) =
        crate::loader::publish_native_preload_reports();
    if native_load_failure_message.is_some() {
        crate::platform::logging::scoped_error_message(
            "native-loader",
            &format!(
                "required native preload verification failed | count={}",
                native_preload_summary.required_failed
            ),
        );
    }

    if let Some(message) = native_load_failure_message {
        let _ = thread::Builder::new()
            .name("bloader-native-load-error".to_string())
            .spawn(move || {
                crate::platform::error_dialog::show_native_load_error(
                    "BLoader Native Module Load Failed", &message,
                );
            });
    } else if let Some(message) = native_load_success_message {
        let _ = thread::Builder::new()
            .name("bloader-native-load-success".to_string())
            .spawn(move || {
                crate::platform::error_dialog::show_native_load_success(
                    "BLoader Native Module Loaded", &message,
                );
            });
    }

    logging::info_message(&format!(
        "{} v{} initialized. {}",
        PKG_NAME, VERSION, crate::platform::i18n::tr("bootstrap.start")
    ));
    logging::info_message(&format!(
        "Locale={}",
        crate::platform::i18n::current_locale()
    ));

    if crate::platform::file_io_policy::writes_allowed() {
        crate::game::file_redirection::install(&config, &game_dir);
    } else {
        logging::scoped_info_message(
            "file-redirection",
            "Legacy UWP read-only mode: file redirection hooks are disabled to prevent target directory/file creation.",
        );
    }
    crate::game::network_hook::install(&config);
    // 加载器网络库：统一安装 WinHTTP 钩子并承载所有内置规则的请求/响应修改
    // （fixes 的外观自动修复、cosmetics 的本地披风/目录规则）。
    let features: Vec<std::sync::Arc<dyn crate::network::Feature>> = vec![
        crate::fixes::network_feature(),
        crate::cosmetics::feature(&config, &game_dir),
    ];
    if let Err(error) = crate::network::install(&game_dir.join("BLoader"), features) {
        logging::scoped_error_message(
            "network",
            &format!("network init failed; game remains unmodified: {error}"),
        );
    }
    schedule_startup_maintenance(startup_logs, config.enable_cosmetics && config.enable_community_capes);

    if config.disable_mod_loading {
        logging::info_message("Mod loading disabled by config.");
    } else {
        crate::platform::logging::write_bootstrap_marker(&format!(
            "bootstrap.mods.load.begin execution={execution_mode} serial=true"
        ));
        crate::loader::load_mods(&game_dir);
        crate::virtual_mods::schedule_ready();
        crate::platform::logging::write_bootstrap_marker(&format!(
            "bootstrap.mods.load.done execution={execution_mode} serial=true"
        ));
    }

    let elapsed = start_time.elapsed();
    logging::info_message(&format!(
        "{} ({:.3}s).",
        crate::platform::i18n::tr("bootstrap.complete"),
        elapsed.as_secs_f64()
    ));

    if config.enable_debug_console {
        crate::platform::console::start_input_listener();
    }
}

const POST_OEP_RUNTIME_IO_DELAY_MS: u64 = 1_500;
const POST_OEP_MAINTENANCE_GRACE_MS: u64 = 3_000;

fn schedule_startup_maintenance(logs: Option<std::path::PathBuf>, refresh_capes: bool) {
    if logs.is_none() && !refresh_capes && !crate::bootstrap::cloud_saves::enabled() {
        return;
    }
    if let Err(error) = thread::Builder::new()
        .name("bloader-startup-maintenance".to_string())
        .spawn(move || {
            crate::platform::utils::lower_current_worker_priority();
            // Measure the delay from actual OEP release, never from DllMain
            // entry or window creation. This is a grace period, not a first-
            // frame signal; long-loading hosts may still be rendering later.
            if !crate::bootstrap::runtime_ready::wait_for(
                crate::bootstrap::runtime_ready::ReadyLevel::Process,
                Duration::from_secs(30),
            ) {
                return;
            }
            crate::bootstrap::runtime_ready::wait_until_oep_delay(POST_OEP_MAINTENANCE_GRACE_MS);
            crate::bootstrap::cloud_saves::check_connection();
            if refresh_capes {
                crate::cosmetics::refresh_community_after_startup();
            }
            if let Some(logs) = logs {
                logging::maintain_after_startup(logs);
            }
        })
    {
        logging::scoped_warn_message("bootstrap", &format!(
            "Post-startup maintenance deferred until next launch: {error}"
        ));
    }
}

fn schedule_post_oep_runtime_io(enable_debug_console: bool, preloader_present: bool) {
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.runtime_io.deferred console=after-oep-immediate stdio=oep+{}ms console_enabled={}",
        POST_OEP_RUNTIME_IO_DELAY_MS, enable_debug_console,
    ));

    match thread::Builder::new()
        .name("bloader-post-oep-runtime-io".to_string())
        .spawn(move || {
            if !crate::bootstrap::runtime_ready::wait_for(
                crate::bootstrap::runtime_ready::ReadyLevel::Process,
                Duration::from_secs(10),
            ) {
                crate::platform::logging::write_bootstrap_marker(
                    "post-oep.runtime_io.skipped reason=oep-release-timeout",
                );
                return;
            }

            if enable_debug_console {
                if preloader_present {
                    unsafe {
                        crate::platform::console::init_console_window_early();
                        crate::platform::console::activate_console_logging();
                    }
                } else {
                    unsafe { crate::platform::console::init_console(); }
                }
                crate::platform::logging::write_bootstrap_marker(
                    "post-oep.console.ready delay_ms=0 stdio_pending=true",
                );
            }

            crate::bootstrap::runtime_ready::wait_until_oep_delay(POST_OEP_RUNTIME_IO_DELAY_MS);

            // LeviLamina/PreLoader owns its own CRT stdout and stderr. The
            // process-wide _dup2/_setvbuf/_flushall binding can race with
            // asynchronous native logger threads and corrupt their streams.
            // Rely on passive live console/CRT observers in delegated mode. No local log-file tailing.
            if !preloader_present {
                unsafe { crate::platform::native_stdio::install_process_capture(); }
                crate::platform::native_stdio::flush_pending();
            }
            // Leave third-party CrashLogger/LeviLamina exception ownership in
            // place. Force-rearming the BLoader top-level filter hijacks it.
            crate::platform::logging::write_bootstrap_marker(&format!(
                "post-oep.runtime_io.ready delay_ms={} console={} stdio={}",
                POST_OEP_RUNTIME_IO_DELAY_MS, enable_debug_console,
                if preloader_present { "reserved-for-PreLoader" } else { "process-crt" },
            ));
        }) {
        Ok(_) => crate::platform::logging::write_bootstrap_marker(
            "bootstrap.runtime_io.defer.spawn.ok",
        ),
        Err(error) => crate::platform::logging::write_bootstrap_marker(&format!(
            "bootstrap.runtime_io.defer.spawn.failed error={error}"
        )),
    }
}

fn report_bootstrap_panic(details: &str, execution_mode: &str) {
    let message = format!("BLoader failed during startup.\n\n{details}");
    crate::platform::logging::emergency_error_message(
        "loader",
        &format!("Bootstrap panic execution={execution_mode}: {details}"),
    );
    crate::platform::logging::write_bootstrap_marker(&format!(
        "bootstrap.panic execution={execution_mode} {details}"
    ));
    crate::platform::error_dialog::show_fatal_error("BLoader Startup Error", &message);
}

fn setup_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let error_msg = panic_info_to_string(info);
        crate::platform::crash_report::capture_rust_panic(&error_msg, true);
        logging::emergency_error_message("loader", &format!("FATAL PANIC: {}", error_msg));
    }));
}

fn panic_info_to_string(info: &PanicHookInfo<'_>) -> String {
    let msg = panic_payload_to_string(info.payload());
    let location = info
        .location()
        .map(|location| format!("{}:{}", location.file(), location.line()))
        .unwrap_or_else(|| "<unknown location>".to_string());
    format!("{msg} at {location}")
}

fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "Unknown panic".to_string()
}
