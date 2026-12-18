// SPDX-License-Identifier: GPL-3.0-only
//! Windows 11, native unpackaged GDK only. Resolve a missing picker through
//! the OS package graph, not a game DLL search or process-wide API detour.
use crate::platform::{logging, runtime_environment, utils};
use std::{
    ffi::c_void,
    fs,
    io::Read,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    ptr,
};
use windows::Win32::{
    Foundation::{APPMODEL_ERROR_NO_PACKAGE, REGDB_E_CLASSNOTREG},
    Storage::{
        FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        },
        Packaging::Appx::{
            GetCurrentPackageFullName, PackageDependencyLifetimeKind_Process,
            PackageDependencyProcessorArchitectures_X64,
        },
    },
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        Memory::{GetProcessHeap, HEAP_FLAGS, HeapFree},
        WinRT::{RO_INIT_MULTITHREADED, RoGetActivationFactory, RoInitialize, RoUninitialize},
    },
};
use windows::core::{HRESULT, HSTRING, IInspectable, PCWSTR, PWSTR, s, w};

const PICKER: &str = "Microsoft.Windows.Storage.Pickers.FileOpenPicker";
const FAMILY: PCWSTR = w!("Microsoft.WindowsAppRuntime.1.8_8wekyb3d8bbwe");
const MIN_VERSION: u64 = (8000u64 << 48) | (770 << 32) | (947 << 16);
const PUBLISHER: &str =
    "CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US";
const MANIFEST_NS: &str = "http://schemas.microsoft.com/appx/manifest/foundation/windows10";
const MAX_MANIFEST: u64 = 128 * 1024;

/// Eligibility only. Manifest text is never passed to a loader or used to choose a DLL.
fn game_manifest(xml: &str) -> Option<&'static str> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 4096,
            entity_resolver: None,
        },
    )
    .ok()?;
    let package = doc.root_element();
    if !package.has_tag_name((MANIFEST_NS, "Package")) {
        return None;
    }
    let child = |tag: &str| {
        package
            .children()
            .find(|n| n.has_tag_name((MANIFEST_NS, tag)))
    };
    let identity = child("Identity")?;
    if identity.attribute("Publisher")? != PUBLISHER
        || identity.attribute("ProcessorArchitecture")? != "x64"
    {
        return None;
    }
    let name = identity.attribute("Name")?;
    let root = if name.eq_ignore_ascii_case("Microsoft.MinecraftUWP") {
        "Minecraft Bedrock"
    } else if name.eq_ignore_ascii_case("Microsoft.MinecraftWindowsBeta") {
        "Minecraft Bedrock Preview"
    } else {
        return None;
    };
    if !child("Applications")?.children().any(|n| {
        n.has_tag_name((MANIFEST_NS, "Application"))
            && n.attribute("Executable")
                .is_some_and(|s| s.eq_ignore_ascii_case("Minecraft.Windows.exe"))
    }) {
        return None;
    }
    let mut runtimes = child("Dependencies")?.children().filter(|n| {
        n.has_tag_name((MANIFEST_NS, "PackageDependency"))
            && n.attribute("Name")
                .is_some_and(|s| s.starts_with("Microsoft.WindowsAppRuntime."))
    });
    let runtime = runtimes.next()?;
    (runtimes.next().is_none()
        && runtime.attribute("Name")? == "Microsoft.WindowsAppRuntime.1.8"
        && runtime.attribute("Publisher")? == PUBLISHER
        && runtime.attribute("MinVersion")? == "8000.770.947.0")
        .then_some(root)
}

fn instance(exe: &Path) -> Option<&'static str> {
    if !exe
        .file_name()?
        .eq_ignore_ascii_case("Minecraft.Windows.exe")
    {
        return None;
    }
    let path = exe.parent()?.join("AppxManifest.xml");
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file()
        || meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_OFFLINE.0) != 0
        || meta.len() > MAX_MANIFEST
    {
        return None;
    }
    let mut text = String::new();
    if fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .ok()?
        .take(MAX_MANIFEST + 1)
        .read_to_string(&mut text)
        .ok()? as u64
        > MAX_MANIFEST
    {
        return None;
    }
    game_manifest(&text)
}

fn is_unpackaged() -> bool {
    unsafe { GetCurrentPackageFullName(&mut 0, None) == APPMODEL_ERROR_NO_PACKAGE }
}

/// Called after the loader lock has been released and before the game entry point.
pub fn prepare(config: &crate::config::Config) {
    if !cfg!(target_arch = "x86_64")
        || runtime_environment::prime_detection().is_wine()
        || !is_unpackaged()
    {
        return;
    }
    let exe = utils::get_exe_path();
    let Some(edition) = instance(&exe) else {
        return;
    };
    if config.audit_resource_packs == Some(true) {
        let root = exe
            .parent()
            .and_then(|dir| crate::game::file_redirection::audit_root(config, dir, edition));
        if let Some(root) = root {
            let report = crate::game::pack_audit::inspect(&root, true);
            // Only aggregate counts go to logs. Avoid player IDs, worlds and filenames.
            let summary = format!(
                "content.zipe candidates={} entries={} skipped={} custom_rules={} (read-only, not a safety verdict)",
                report.candidates.len(),
                report.entries,
                report.skipped,
                config.file_redirections.len()
            );
            if report.candidates.is_empty() && report.skipped == 0 {
                logging::scoped_info_message("pack-audit", &summary);
            } else {
                logging::scoped_warn_message("pack-audit", &summary);
            }
        } else {
            logging::scoped_warn_message(
                "pack-audit",
                "Game data root was unavailable; no scan performed.",
            );
        }
    }
    let outcome = std::thread::Builder::new()
        .name("bloader-picker".into())
        .spawn(connect)
        .ok()
        .and_then(|worker| worker.join().ok())
        .unwrap_or(Outcome::Skipped("worker-unavailable"));
    if matches!(outcome, Outcome::Unavailable("create" | "add", _)) {
        logging::scoped_warn_message(
            "unpackaged-picker",
            &format!(
                "{outcome:?}: Windows could not add the package. Check Microsoft's Windows App Runtime 1.8 x64 (at least 8000.770.947.0) from the official Windows App SDK site; no DLL was downloaded or copied."
            ),
        );
    } else {
        logging::scoped_info_message("unpackaged-picker", &format!("{outcome:?}"));
    }
}

// Win11-only functions must never become hard imports: BLoader is used on
// Win10, too. These are the appmodel.h signatures (PACKAGE_VERSION is u64).
type Create = unsafe extern "system" fn(
    *mut c_void,
    PCWSTR,
    u64,
    u32,
    i32,
    PCWSTR,
    u32,
    *mut PWSTR,
) -> HRESULT;
type Add = unsafe extern "system" fn(PCWSTR, i32, u32, *mut *mut c_void, *mut PWSTR) -> HRESULT;
type Delete = unsafe extern "system" fn(PCWSTR) -> HRESULT;
type Remove = unsafe extern "system" fn(*mut c_void) -> HRESULT;

struct Api {
    create: Create,
    add: Add,
    delete: Delete,
    remove: Remove,
}
impl Api {
    fn get() -> Option<Self> {
        // SAFETY: Windows owns the already-loaded kernelbase for the process
        // lifetime. Resolve every entry, including rollback, before calling it.
        unsafe {
            let kernel = GetModuleHandleW(w!("kernelbase.dll")).ok()?;
            Some(Self {
                create: std::mem::transmute::<_, Create>(GetProcAddress(
                    kernel,
                    s!("TryCreatePackageDependency"),
                )?),
                add: std::mem::transmute::<_, Add>(GetProcAddress(
                    kernel,
                    s!("AddPackageDependency"),
                )?),
                delete: std::mem::transmute::<_, Delete>(GetProcAddress(
                    kernel,
                    s!("DeletePackageDependency"),
                )?),
                remove: std::mem::transmute::<_, Remove>(GetProcAddress(
                    kernel,
                    s!("RemovePackageDependency"),
                )?),
            })
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Existing,
    Added,
    Unavailable(&'static str, HRESULT),
    Skipped(&'static str),
}

fn probe(class: &str) -> Result<(), HRESULT> {
    // No picker instance or UI is created. Drop the COM reference on this apartment.
    unsafe { RoGetActivationFactory::<IInspectable>(&HSTRING::from(class)) }
        .map(drop)
        .map_err(|err| err.code())
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

fn connect() -> Outcome {
    if !is_unpackaged() {
        return Outcome::Skipped("packaged-or-unknown");
    }
    let Some(api) = Api::get() else {
        return Outcome::Skipped("no-dynamic-dependencies");
    };
    // This runs on a dedicated thread. Don't choose the game's COM apartment.
    if let Err(err) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        return Outcome::Unavailable("ro-init", err.code());
    }
    let _apartment = Apartment;
    resolve(probe(PICKER), || {
        if unsafe { GetModuleHandleW(w!("Microsoft.WindowsAppRuntime.dll")) }.is_ok() {
            return Outcome::Skipped("runtime-already-loaded");
        }
        add_framework(&api, || probe(PICKER))
    })
}

fn resolve(system: Result<(), HRESULT>, fallback: impl FnOnce() -> Outcome) -> Outcome {
    match system {
        Ok(()) => Outcome::Existing,
        Err(REGDB_E_CLASSNOTREG) => fallback(),
        Err(hr) => Outcome::Unavailable("system", hr),
    }
}

fn add_framework(api: &Api, retry: impl FnOnce() -> Result<(), HRESULT>) -> Outcome {
    // SAFETY: appmodel.h, current user, x64, process lifetime, no special
    // options. The family and floor are constant, never supplied by a pack.
    unsafe {
        let Ok(heap) = GetProcessHeap() else {
            return Outcome::Skipped("no-heap");
        };
        let mut id = PWSTR::null();
        let hr = (api.create)(
            ptr::null_mut(),
            FAMILY,
            MIN_VERSION,
            PackageDependencyProcessorArchitectures_X64.0 as u32,
            PackageDependencyLifetimeKind_Process.0,
            PCWSTR::null(),
            0,
            &mut id,
        );
        if id.is_null() {
            return Outcome::Unavailable("create", hr);
        }
        if hr.is_err() {
            let _ = HeapFree(heap, HEAP_FLAGS(0), Some(id.0.cast()));
            return Outcome::Unavailable("create", hr);
        }
        let mut context = ptr::null_mut();
        // Append behind any existing dependencies; do not promote this package.
        let hr = (api.add)(PCWSTR(id.0), i32::MIN, 0, &mut context, ptr::null_mut());
        let outcome = if hr.is_err() || context.is_null() {
            Outcome::Unavailable("add", hr)
        } else {
            match retry() {
                Ok(()) => Outcome::Added,
                Err(err) => {
                    let hr = (api.remove)(context);
                    if hr.is_err() {
                        Outcome::Unavailable("rollback", hr)
                    } else {
                        Outcome::Unavailable("picker", err)
                    }
                }
            }
        };
        let outcome = if outcome != Outcome::Added {
            let hr = (api.delete)(PCWSTR(id.0));
            if hr.is_err() {
                Outcome::Unavailable("delete", hr)
            } else {
                outcome
            }
        } else {
            outcome
        };
        // On success the OS releases both references on process exit.
        let _ = HeapFree(heap, HEAP_FLAGS(0), Some(id.0.cast()));
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> String {
        format!(
            r#"<Package xmlns="{MANIFEST_NS}">
        <Identity Name="Microsoft.MinecraftUWP" Publisher="{PUBLISHER}" ProcessorArchitecture="x64" />
        <Dependencies><PackageDependency Name="Microsoft.WindowsAppRuntime.1.8" Publisher="{PUBLISHER}" MinVersion="8000.770.947.0" /></Dependencies>
        <Applications><Application Executable="Minecraft.Windows.exe" /></Applications>
        </Package>"#
        )
    }

    #[test]
    fn only_the_declared_game_framework_is_eligible() {
        let xml = manifest();
        assert_eq!(game_manifest(&xml), Some("Minecraft Bedrock"));
        assert_eq!(
            game_manifest(&xml.replace("Microsoft.MinecraftUWP", "Microsoft.MinecraftWindowsBeta")),
            Some("Minecraft Bedrock Preview")
        );
        for (before, after) in [
            ("Microsoft.MinecraftUWP", "Other.App"),
            ("Minecraft.Windows.exe", "Other.exe"),
            ("x64", "arm64"),
            (PUBLISHER, "Unknown"),
            ("1.8", "1.9"),
            ("8000.770.947.0", "8000.770.947.1"),
            (MANIFEST_NS, "http://unknown"),
        ] {
            assert_eq!(game_manifest(&xml.replace(before, after)), None);
        }
        assert!(game_manifest("not an XML manifest").is_none());
        assert!(
            game_manifest(&xml.replace(
                "</Dependencies>",
                r#"<PackageDependency Name="Microsoft.WindowsAppRuntime.2" /></Dependencies>"#
            ))
            .is_none()
        );
    }

    #[test]
    fn regular_tools_are_not_eligible() {
        assert_eq!(instance(Path::new(r"C:\Tools\editor.exe")), None);
        assert_eq!(instance(&std::env::current_exe().unwrap()), None);
    }

    #[test]
    fn system_success_and_unrelated_errors_never_use_fallback() {
        use windows::Win32::Foundation::E_ACCESSDENIED;
        assert_eq!(
            resolve(Ok(()), || panic!("must not add a package")),
            Outcome::Existing
        );
        assert_eq!(
            resolve(Err(E_ACCESSDENIED), || panic!(
                "must not bypass access checks"
            )),
            Outcome::Unavailable("system", E_ACCESSDENIED)
        );
        assert_eq!(
            resolve(Err(REGDB_E_CLASSNOTREG), || Outcome::Skipped("absent")),
            Outcome::Skipped("absent")
        );
    }

    #[test]
    #[ignore = "run alone in a fresh Windows 11 process with App Runtime 1.8 installed"]
    fn rollback_removes_process_dependency() {
        use windows::Win32::Foundation::E_FAIL;
        let api = Api::get().unwrap();
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED).unwrap();
        }
        let _apartment = Apartment;
        assert_eq!(probe(PICKER), Err(REGDB_E_CLASSNOTREG));
        // Exercise real add/remove with a simulated retry failure, without loading the DLL.
        assert_eq!(
            add_framework(&api, || Err(E_FAIL)),
            Outcome::Unavailable("picker", E_FAIL)
        );
        assert_eq!(probe(PICKER), Err(REGDB_E_CLASSNOTREG));
    }

    #[test]
    #[ignore = "run alone in a fresh Windows 11 process with App Runtime 1.8 installed"]
    fn real_picker_factories() {
        let start = std::time::Instant::now();
        let result = std::thread::spawn(connect).join().unwrap();
        eprintln!("first: {result:?} ({:?})", start.elapsed());
        assert_eq!(result, Outcome::Added);
        assert_eq!(
            std::thread::spawn(connect).join().unwrap(),
            Outcome::Existing
        );
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED).unwrap();
        }
        let _apartment = Apartment;
        for name in ["FileOpenPicker", "FileSavePicker", "FolderPicker"] {
            probe(&format!("Microsoft.Windows.Storage.Pickers.{name}")).unwrap();
            eprintln!("{name}: OK");
        }
        let module = unsafe { GetModuleHandleW(w!("Microsoft.WindowsAppRuntime.dll")) }.unwrap();
        let runtime = utils::get_module_path(module.0 as usize);
        let package = runtime
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        eprintln!("resolved: {package}");
        assert!(
            package.starts_with("Microsoft.WindowsAppRuntime.1.8_")
                && package.ends_with("_x64__8wekyb3d8bbwe")
        );
    }
}
