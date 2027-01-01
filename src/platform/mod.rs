pub mod build_info;
pub mod console;
pub mod console_branding;
pub mod console_capture;
pub mod crash_report;
pub mod error_dialog;
pub mod file_io_policy;
pub(crate) mod hook;
pub mod i18n;
pub mod logging;
pub mod mod_diagnostics;
pub mod native_stdio;
pub mod runtime_environment;
pub mod startup_diagnostics;
pub mod text_encoding;
pub mod utils;
mod msvc_intrinsics;

pub(crate) mod symbol_buffer;
