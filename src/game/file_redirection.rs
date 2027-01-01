use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::c_void;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::platform::hook::Hook;
use windows::Win32::Foundation::{GetLastError, HANDLE, SetLastError};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CREATEFILE2_EXTENDED_PARAMETERS, FILE_CREATION_DISPOSITION, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_MODE, FIND_FIRST_EX_FLAGS, FINDEX_INFO_LEVELS, FINDEX_SEARCH_OPS,
    GET_FILEEX_INFO_LEVELS, MOVE_FILE_FLAGS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::core::{BOOL, PCSTR, PCWSTR, s, w};

use crate::config::Config;
use crate::platform::logging;

type CreateFileWFn = unsafe extern "system" fn(
    PCWSTR,
    u32,
    FILE_SHARE_MODE,
    *const SECURITY_ATTRIBUTES,
    FILE_CREATION_DISPOSITION,
    FILE_FLAGS_AND_ATTRIBUTES,
    HANDLE,
) -> HANDLE;
type CreateFileFromAppWFn = unsafe extern "system" fn(
    PCWSTR,
    u32,
    u32,
    *const SECURITY_ATTRIBUTES,
    u32,
    u32,
    HANDLE,
) -> HANDLE;
type CreateFile2Fn = unsafe extern "system" fn(
    PCWSTR,
    u32,
    FILE_SHARE_MODE,
    FILE_CREATION_DISPOSITION,
    *const CREATEFILE2_EXTENDED_PARAMETERS,
) -> HANDLE;
type CreateFile2FromAppWFn = unsafe extern "system" fn(
    PCWSTR,
    u32,
    u32,
    u32,
    *const CREATEFILE2_EXTENDED_PARAMETERS,
) -> HANDLE;
type NtStatus = i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct NtUnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NtObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *mut NtUnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

type NtCreateFileFn = unsafe extern "system" fn(
    *mut HANDLE,
    u32,
    *mut NtObjectAttributes,
    *mut c_void,
    *mut i64,
    u32,
    u32,
    u32,
    u32,
    *mut c_void,
    u32,
) -> NtStatus;
type NtOpenFileFn = unsafe extern "system" fn(
    *mut HANDLE,
    u32,
    *mut NtObjectAttributes,
    *mut c_void,
    u32,
    u32,
) -> NtStatus;
type NtDeleteFileFn = unsafe extern "system" fn(*mut NtObjectAttributes) -> NtStatus;
type NtQueryAttributesFileFn =
    unsafe extern "system" fn(*mut NtObjectAttributes, *mut c_void) -> NtStatus;
type NtSetInformationFileFn =
    unsafe extern "system" fn(HANDLE, *mut c_void, *mut c_void, u32, u32) -> NtStatus;

static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static REDIRECTION_STATE: OnceLock<RedirectionState> = OnceLock::new();
static REDIRECT_LOG_COUNT: AtomicUsize = AtomicUsize::new(0);
const REDIRECT_LOG_LIMIT: usize = 4096;

static ORIGINAL_CREATE_FILE_W: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_FILE_FROM_APP_W: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_FILE2: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_CREATE_FILE2_FROM_APP_W: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_NT_CREATE_FILE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_NT_OPEN_FILE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_NT_DELETE_FILE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_NT_QUERY_ATTRIBUTES_FILE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_NT_QUERY_FULL_ATTRIBUTES_FILE: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_NT_SET_INFORMATION_FILE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static IN_FILE_REDIRECTION_HOOK: Cell<bool> = const { Cell::new(false) };
}

struct HookGuard;

impl HookGuard {
    fn enter() -> Option<Self> {
        IN_FILE_REDIRECTION_HOOK.with(|flag| {
            if flag.get() {
                None
            } else {
                flag.set(true);
                Some(Self)
            }
        })
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        IN_FILE_REDIRECTION_HOOK.with(|flag| flag.set(false));
    }
}

#[derive(Debug)]
struct RedirectionState {
    game_dir: PathBuf,
    rules: Vec<RuntimeRule>,
    index: Option<HashMap<String, usize>>,
}

#[derive(Debug)]
struct RuntimeRule {
    source: String,
    source_key: String,
    target: String,
    target_namespace: WindowsNamespace,
    directory: bool,
    // Existing skin-pack input, not a data directory the loader may provision.
    existing_pack_manifest: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsNamespace {
    None,
    Extended,
    Nt,
}

struct RedirectedWidePath {
    path: String,
    wide: Vec<u16>,
    auto_create_parent: bool,
}

struct MappedRedirect {
    path: String,
    auto_create_parent: bool,
}

impl MappedRedirect {
    fn into_wide(self) -> RedirectedWidePath {
        RedirectedWidePath {
            wide: wide_null(&self.path),
            path: self.path,
            auto_create_parent: self.auto_create_parent,
        }
    }
}

struct NtRedirectContext {
    wide: Vec<u16>,
    unicode: NtUnicodeString,
    attributes: NtObjectAttributes,
}

impl NtRedirectContext {
    fn object_attributes(&mut self) -> *mut NtObjectAttributes {
        self.unicode.buffer = self.wide.as_mut_ptr();
        self.attributes.object_name = &mut self.unicode;
        &mut self.attributes
    }
}

pub fn install(config: &Config, game_dir: &Path) -> bool {
    let state = RedirectionState::from_config(config, game_dir);
    if state.rules.is_empty() {
        if config.enable_redirection {
            logging::warn_message("[file-redirection] enabled but no usable rules were found.");
        } else {
            logging::info_message(
                "[file-redirection] no custom rules and data root redirection is disabled.",
            );
        }
        return false;
    }

    prepare_rule_targets(&state);
    let rule_count = state.rules.len();
    for (index, rule) in state.rules.iter().enumerate() {
        logging::scoped_debug_message(
            "file-redirection",
            &format!(
                "rule[{index}] priority=longest-first kind={} source={} target={} target_namespace={:?}",
                if rule.directory { "directory" } else { "file" },
                rule.source,
                rule.target,
                rule.target_namespace,
            ),
        );
    }

    if REDIRECTION_STATE.set(state).is_err() {
        logging::scoped_warn_message(
            "file-redirection",
            "redirection state was already initialized; keeping the first installed rule set",
        );
    }

    if HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return true;
    }

    let installed = unsafe { install_file_hooks() };
    if installed == 0 {
        HOOK_INSTALLED.store(false, Ordering::SeqCst);
        logging::warn_message("[file-redirection] failed to install file API hooks.");
        return false;
    }

    if let Err(error) = unsafe { Hook::enable_all_hooks() } {
        HOOK_INSTALLED.store(false, Ordering::SeqCst);
        logging::warn_message(&format!(
            "[file-redirection] failed to enable hooks: {error:?}"
        ));
        return false;
    }

    logging::scoped_info_message(
        "file-redirection",
        &format!(
            "file redirection active mode={} rules={} custom={} hooks={installed}",
            if config.enable_redirection {
                "instance-data"
            } else {
                "custom-only"
            },
            rule_count,
            config.file_redirections.len()
        ),
    );
    true
}

impl RedirectionState {
    fn from_config(config: &Config, game_dir: &Path) -> Self {
        let game_dir = game_dir.to_path_buf();
        let mut rules = Vec::new();

        for redirection in &config.file_redirections {
            let directory = redirection
                .kind
                .as_deref()
                .map(|kind| kind.eq_ignore_ascii_case("directory"))
                .unwrap_or(true);
            if let Some(rule) = RuntimeRule::from_config(
                &game_dir,
                &redirection.source,
                &redirection.target,
                directory,
            )
            .and_then(RuntimeRule::with_existing_pack_requirement)
            {
                rules.push(rule);
            }
        }

        if config.enable_redirection {
            if let Some(redirection_root) = default_redirection_root(config, &game_dir) {
                add_known_data_root_rules(&mut rules, &redirection_root);
            }
        }

        Self::new(game_dir, rules)
    }

    fn new(game_dir: PathBuf, mut rules: Vec<RuntimeRule>) -> Self {
        rules.sort_by(|left, right| {
            right
                .source
                .len()
                .cmp(&left.source.len())
                .then_with(|| left.source_key.cmp(&right.source_key))
        });
        let mut seen = HashSet::new();
        rules.retain(|rule| seen.insert(rule.source_key.clone()));

        // A short contiguous scan wins for the usual handful of rules.
        // Larger rule sets look up only exact paths and component ancestors.
        let index = (rules.len() > 4).then(|| {
            rules
                .iter()
                .enumerate()
                .map(|(i, r)| (r.source_key.clone(), i))
                .collect()
        });
        Self {
            game_dir,
            rules,
            index,
        }
    }

    #[cfg(test)]
    fn redirect_path(&self, requested: &str) -> Option<String> {
        self.redirect_path_impl(requested, true)
            .map(|mapped| mapped.path)
    }

    fn redirect_absolute_path(&self, requested: &str) -> Option<String> {
        self.redirect_path_impl(requested, false)
            .map(|mapped| mapped.path)
    }

    fn redirect_path_impl(&self, requested: &str, allow_relative: bool) -> Option<MappedRedirect> {
        if self.rules.is_empty() {
            return None;
        }
        let (input_namespace, stripped) = split_windows_namespace(requested);
        let requested = if is_absolute_windows_path(&stripped) {
            let path = stripped.trim();
            if simple_absolute(path) {
                Cow::Borrowed(path)
            } else {
                Cow::Owned(canonicalize_lexical_windows_path(path))
            }
        } else {
            if !allow_relative
                || input_namespace != WindowsNamespace::None
                || is_root_or_drive_relative(&stripped)
            {
                return None;
            }
            Cow::Owned(canonicalize_lexical_windows_path(
                &self.game_dir.join(stripped.as_ref()).to_string_lossy(),
            ))
        };
        let rule = self.match_rule(&requested)?;
        // A pack can be removed after the launcher writes its config, or even
        // after this rule set is published. Do not revive it on a later access.
        if let Some(manifest) = &rule.existing_pack_manifest {
            if !std::fs::metadata(manifest).is_ok_and(|m| m.is_file() && m.len() > 0) {
                return None;
            }
        }
        let namespace = if input_namespace == WindowsNamespace::None {
            rule.target_namespace
        } else {
            input_namespace
        };
        let suffix = requested.get(rule.source.len()..)?;
        let path = apply_windows_namespace(namespace, &rule.target, suffix);
        Some(MappedRedirect {
            path,
            auto_create_parent: rule.existing_pack_manifest.is_none(),
        })
    }

    fn match_rule(&self, path: &str) -> Option<&RuntimeRule> {
        let Some(index) = &self.index else {
            return self.rules.iter().find(|rule| {
                path.get(..rule.source.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&rule.source))
                    && (path.len() == rule.source.len()
                        || rule.directory && path.as_bytes()[rule.source.len()] == b'\\')
            });
        };
        let key = path.to_ascii_lowercase();
        if let Some(&i) = index.get(key.as_str()) {
            return Some(&self.rules[i]);
        }
        for (offset, _) in key.rmatch_indices('\\') {
            if let Some(&i) = index.get(&key[..offset]) {
                if self.rules[i].directory {
                    return Some(&self.rules[i]);
                }
            }
        }
        None
    }
}

impl RuntimeRule {
    fn from_config(game_dir: &Path, source: &str, target: &str, directory: bool) -> Option<Self> {
        if source.trim().is_empty() || target.trim().is_empty() {
            return None;
        }

        let (_, source) = resolve_configured_path(game_dir, source)?;
        let (target_namespace, target) = resolve_configured_path(game_dir, target)?;
        if source.is_empty() || target.is_empty() {
            return None;
        }

        let source_key = source.to_ascii_lowercase();

        Some(Self {
            source,
            source_key,
            target,
            target_namespace,
            directory,
            existing_pack_manifest: None,
        })
    }

    fn with_existing_pack_requirement(mut self) -> Option<Self> {
        const VANILLA_SOURCE: &str = r"data\skin_packs\vanilla";
        if self.source_key != VANILLA_SOURCE
            && !self.source_key.ends_with(r"\data\skin_packs\vanilla")
        {
            return Some(self);
        }
        let manifest = Path::new(&self.target).join("manifest.json");
        if !self.directory || !usable_skin_manifest(&manifest) {
            logging::scoped_info_message(
                "file-redirection",
                &format!(
                    "skin pack unavailable; retaining vanilla resources | target={}",
                    self.target
                ),
            );
            return None;
        }
        self.existing_pack_manifest = Some(manifest);
        Some(self)
    }
}

fn usable_skin_manifest(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    // Match BMCBL's admission of BOM-prefixed and JSON-with-comments skin packs.
    let raw = raw.trim_start_matches('\u{feff}');
    let parsed = serde_json::from_str::<serde_json::Value>(raw)
        .or_else(|_| serde_json::from_str(&strip_manifest_comments(raw)));
    parsed.is_ok_and(|manifest| {
        manifest
            .as_object()
            .is_some_and(|fields| !fields.is_empty())
    })
}

fn strip_manifest_comments(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            output.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    output.push(next);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
        } else if c == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    for next in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                    output.push('\n');
                    continue;
                }
                Some('*') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '*' && chars.next_if_eq(&'/').is_some() {
                            break;
                        }
                    }
                    output.push(' ');
                    continue;
                }
                _ => {}
            }
        }
        output.push(c);
    }
    output
}

/// Resolve the same data root as the game, without creating rule targets or installing hooks.
pub(crate) fn audit_root(config: &Config, game_dir: &Path, edition: &str) -> Option<PathBuf> {
    let root = PathBuf::from(env::var_os("APPDATA")?).join(edition);
    let state = RedirectionState::from_config(config, game_dir);
    match state.redirect_absolute_path(root.to_str()?) {
        Some(target) => Some(PathBuf::from(target)),
        None if config.enable_redirection => None,
        None => Some(root),
    }
}

fn default_redirection_root(config: &Config, game_dir: &Path) -> Option<String> {
    let configured = config.redirection_root.trim();
    if configured.is_empty() {
        Some(canonicalize_lexical_windows_path(
            &game_dir.join("Minecraft Bedrock").to_string_lossy(),
        ))
    } else {
        let (namespace, path) = resolve_configured_path(game_dir, configured)?;
        Some(apply_windows_namespace(namespace, &path, ""))
    }
}

fn add_known_data_root_rules(rules: &mut Vec<RuntimeRule>, redirection_root: &str) {
    if redirection_root.is_empty() {
        return;
    }

    if let Ok(appdata) = env::var("APPDATA") {
        let appdata = PathBuf::from(appdata);
        for source in [
            appdata.join("Minecraft Bedrock"),
            appdata.join("Minecraft Bedrock Preview"),
        ] {
            push_runtime_rule(rules, &source, redirection_root);
        }
    }

    if let Ok(local_appdata) = env::var("LOCALAPPDATA") {
        let packages = PathBuf::from(local_appdata).join("Packages");
        for package_name in [
            "Microsoft.MinecraftUWP_8wekyb3d8bbwe",
            "Microsoft.MinecraftWindowsBeta_8wekyb3d8bbwe",
            "Microsoft.MinecraftEducationEdition_8wekyb3d8bbwe",
            "Microsoft.MinecraftEducationEditionBeta_8wekyb3d8bbwe",
            "Microsoft.MinecraftEducationPreview_8wekyb3d8bbwe",
        ] {
            push_runtime_rule(
                rules,
                &packages.join(package_name).join("LocalState"),
                redirection_root,
            );
        }
    }
}

fn push_runtime_rule(rules: &mut Vec<RuntimeRule>, source: &Path, target: &str) {
    if let Some(rule) =
        RuntimeRule::from_config(Path::new(""), &source.to_string_lossy(), target, true)
    {
        rules.push(rule);
    }
}

fn prepare_rule_targets(state: &RedirectionState) {
    for rule in &state.rules {
        if rule.existing_pack_manifest.is_some() {
            continue;
        }
        let target = Path::new(&rule.target);
        let directory = if rule.directory {
            Some(target)
        } else {
            target.parent()
        };
        let Some(directory) = directory else {
            continue;
        };
        if let Err(error) = std::fs::create_dir_all(directory) {
            logging::scoped_warn_message(
                "file-redirection",
                &format!(
                    "failed to prepare redirect target before hooks were enabled | target={} error={error}",
                    directory.display()
                ),
            );
        }
    }
}

fn resolve_configured_path(
    game_dir: &Path,
    configured: &str,
) -> Option<(WindowsNamespace, String)> {
    let (namespace, stripped) = split_windows_namespace(configured);
    if is_absolute_windows_path(&stripped) {
        return Some((namespace, canonicalize_lexical_windows_path(&stripped)));
    }
    if namespace != WindowsNamespace::None || is_root_or_drive_relative(&stripped) {
        return None;
    }
    Some((
        namespace,
        canonicalize_lexical_windows_path(&game_dir.join(stripped.as_ref()).to_string_lossy()),
    ))
}

fn split_windows_namespace(path: &str) -> (WindowsNamespace, Cow<'_, str>) {
    let path = path.trim();
    let path = if path.contains('/') {
        Cow::Owned(path.replace('/', "\\"))
    } else {
        Cow::Borrowed(path)
    };
    let namespace = match path.as_bytes().get(..4) {
        Some(br"\\?\") => WindowsNamespace::Extended,
        Some(br"\??\") => WindowsNamespace::Nt,
        _ => return (WindowsNamespace::None, path),
    };
    if path
        .as_bytes()
        .get(4..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(br"unc\"))
    {
        return (namespace, Cow::Owned(format!(r"\\{}", &path[8..])));
    }
    let inner = match path {
        Cow::Borrowed(path) => Cow::Borrowed(&path[4..]),
        Cow::Owned(mut path) => {
            path.drain(..4);
            Cow::Owned(path)
        }
    };
    (namespace, inner)
}

/// Here slash and namespace normalization are done. Skip allocating a
/// component stack for ordinary paths, but keep the existing lexical fallbacks
/// for roots, repeated separators, UNC, and dot/dot-dot components.
fn simple_absolute(path: &str) -> bool {
    let rest = if let Some(rest) = path.strip_prefix(r"\\") {
        rest
    } else if let Some(rest) = path.get(3..) {
        rest
    } else {
        return false;
    };
    rest.split('\\')
        .all(|c| !c.is_empty() && c != "." && c != "..")
}

// Join a normalized target and its original suffix exactly once. The UNC
// decision and trimming are on their concatenation, just as before.
fn apply_windows_namespace(namespace: WindowsNamespace, path: &str, suffix: &str) -> String {
    let unc = path.starts_with(r"\\")
        || (path == r"\" && suffix.starts_with('\\'))
        || (path.is_empty() && suffix.starts_with(r"\\"));
    let prefix = match (namespace, unc) {
        (WindowsNamespace::None, _) => "",
        (WindowsNamespace::Extended, true) => r"\\?\UNC\",
        (WindowsNamespace::Extended, false) => r"\\?\",
        (WindowsNamespace::Nt, true) => r"\??\UNC\",
        (WindowsNamespace::Nt, false) => r"\??\",
    };
    let (path, suffix) = if namespace != WindowsNamespace::None && unc {
        let path = path.trim_start_matches('\\');
        let suffix = if path.is_empty() { suffix.trim_start_matches('\\') } else { suffix };
        (path, suffix)
    } else {
        (path, suffix)
    };
    let mut output = String::with_capacity(prefix.len() + path.len() + suffix.len());
    output.push_str(prefix);
    output.push_str(path);
    output.push_str(suffix);
    output
}

fn is_absolute_windows_path(path: &str) -> bool {
    if path.starts_with(r"\\") {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\'
}

fn is_root_or_drive_relative(path: &str) -> bool {
    if path.starts_with('\\') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && (bytes.len() < 3 || bytes[2] != b'\\')
}

fn canonicalize_lexical_windows_path(path: &str) -> String {
    let path = path.trim();
    let path = if path.contains('/') { Cow::Owned(path.replace('/', "\\")) } else { Cow::Borrowed(path) };
    if path.is_empty() {
        return path.into_owned();
    }

    if let Some(rest) = path.strip_prefix(r"\\") {
        let mut components = rest.split('\\').filter(|component| !component.is_empty());
        let Some(server) = components.next() else {
            return r"\\".to_string();
        };
        let Some(share) = components.next() else {
            return format!(r"\\{server}");
        };
        let mut stack: Vec<&str> = Vec::new();
        for component in components {
            match component {
                "." => {}
                ".." => {
                    stack.pop();
                }
                _ => stack.push(component),
            }
        }
        let mut output = format!(r"\\{server}\{share}");
        for component in stack {
            output.push('\\');
            output.push_str(component);
        }
        return output;
    }

    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
        let drive = &path[..2];
        let mut stack: Vec<&str> = Vec::new();
        for component in path[3..]
            .split('\\')
            .filter(|component| !component.is_empty())
        {
            match component {
                "." => {}
                ".." => {
                    stack.pop();
                }
                _ => stack.push(component),
            }
        }
        let size = 3 + stack.iter().map(|part| part.len()).sum::<usize>() + stack.len().saturating_sub(1);
        let mut output = String::with_capacity(size);
        output.push_str(drive);
        output.push('\\');
        for (index, component) in stack.into_iter().enumerate() {
            if index != 0 { output.push('\\'); }
            output.push_str(component);
        }
        return output;
    }

    let mut stack: Vec<&str> = Vec::new();
    for component in path.split('\\').filter(|component| !component.is_empty()) {
        match component {
            "." => {}
            ".." => {
                if stack.last().is_some_and(|last| *last != "..") {
                    stack.pop();
                } else {
                    stack.push(component);
                }
            }
            _ => stack.push(component),
        }
    }
    stack.join(r"\")
}

unsafe fn install_file_hooks() -> usize {
    let mut installed = 0;

    macro_rules! kernel_hook {
        ($name:literal, $detour:expr, $slot:expr) => {
            installed +=
                hook_kernel_export(s!($name), $name, $detour as *mut c_void, $slot) as usize;
        };
    }
    macro_rules! ntdll_hook {
        ($name:literal, $detour:expr, $slot:expr) => {
            installed +=
                hook_ntdll_export(s!($name), $name, $detour as *mut c_void, $slot) as usize;
        };
    }

    kernel_hook!("CreateFileW", detour_create_file_w, &ORIGINAL_CREATE_FILE_W);
    kernel_hook!(
        "CreateFileFromAppW",
        detour_create_file_from_app_w,
        &ORIGINAL_CREATE_FILE_FROM_APP_W
    );
    kernel_hook!("CreateFile2", detour_create_file2, &ORIGINAL_CREATE_FILE2);
    kernel_hook!(
        "CreateFile2FromAppW",
        detour_create_file2_from_app_w,
        &ORIGINAL_CREATE_FILE2_FROM_APP_W
    );
    installed += install_win32_path_routes();

    ntdll_hook!(
        "NtCreateFile",
        detour_nt_create_file,
        &ORIGINAL_NT_CREATE_FILE
    );
    ntdll_hook!("NtOpenFile", detour_nt_open_file, &ORIGINAL_NT_OPEN_FILE);
    ntdll_hook!(
        "NtDeleteFile",
        detour_nt_delete_file,
        &ORIGINAL_NT_DELETE_FILE
    );
    ntdll_hook!(
        "NtQueryAttributesFile",
        detour_nt_query_attributes_file,
        &ORIGINAL_NT_QUERY_ATTRIBUTES_FILE
    );
    ntdll_hook!(
        "NtQueryFullAttributesFile",
        detour_nt_query_full_attributes_file,
        &ORIGINAL_NT_QUERY_FULL_ATTRIBUTES_FILE
    );
    ntdll_hook!(
        "NtSetInformationFile",
        detour_nt_set_information_file,
        &ORIGINAL_NT_SET_INFORMATION_FILE
    );

    installed
}

unsafe fn hook_kernel_export(
    proc_name: PCSTR,
    label: &str,
    detour: *mut c_void,
    original: &AtomicUsize,
) -> bool {
    hook_export_from_modules(
        proc_name,
        label,
        detour,
        original,
        &[w!("KernelBase.dll"), w!("kernel32.dll")],
    )
}

unsafe fn hook_ntdll_export(
    proc_name: PCSTR,
    label: &str,
    detour: *mut c_void,
    original: &AtomicUsize,
) -> bool {
    hook_export_from_modules(proc_name, label, detour, original, &[w!("ntdll.dll")])
}

unsafe fn hook_export_from_modules(
    proc_name: PCSTR,
    label: &str,
    detour: *mut c_void,
    original: &AtomicUsize,
    module_names: &[PCWSTR],
) -> bool {
    if original.load(Ordering::Acquire) != 0 {
        return false;
    }

    for &module_name in module_names {
        let Ok(module) = GetModuleHandleW(module_name) else {
            continue;
        };
        if module.is_invalid() {
            continue;
        }
        let Some(proc) = GetProcAddress(module, proc_name) else {
            continue;
        };

        match Hook::create_hook(proc as *mut c_void, detour) {
            Ok(trampoline) => {
                original.store(trampoline as usize, Ordering::Release);
                logging::scoped_debug_message(
                    "file-redirection",
                    &format!("hook installed api={label} target=0x{:X}", proc as usize),
                );
                return true;
            }
            Err(error) => {
                logging::scoped_warn_message(
                    "file-redirection",
                    &format!("failed to hook {label}: {error:?}"),
                );
                return false;
            }
        }
    }

    logging::scoped_debug_message(
        "file-redirection",
        &format!("hook export unavailable api={label}"),
    );
    false
}

macro_rules! guard_or_call_original {
    ($original:expr $(, $arg:expr)* $(,)?) => {
        let Some(_redirect_guard) = HookGuard::enter() else {
            return $original($($arg),*);
        };
    };
}

fn creation_disposition_creates(value: u32) -> bool {
    matches!(value, 1 | 2 | 4)
}

fn prepare_redirect_parent(
    api: &str,
    redirected: Option<&RedirectedWidePath>,
    creation_disposition: u32,
) {
    if !creation_disposition_creates(creation_disposition) {
        return;
    }
    let Some(redirected) = redirected else {
        return;
    };
    if !redirected.auto_create_parent {
        return;
    }
    let (_, target) = split_windows_namespace(&redirected.path);
    let target = Path::new(target.as_ref());
    let Some(parent) = target.parent() else {
        return;
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return;
    }

    match std::fs::create_dir_all(parent) {
        Ok(()) => logging::scoped_debug_message(
            "file-redirection",
            &format!(
                "prepared redirect parent api={} disposition={} parent={}",
                api,
                creation_disposition,
                parent.display()
            ),
        ),
        Err(error) => logging::scoped_warn_message(
            "file-redirection",
            &format!(
                "failed to prepare redirect parent api={} disposition={} parent={} error={error}",
                api,
                creation_disposition,
                parent.display()
            ),
        ),
    }
}

/// Minecraft uses OPEN_EXISTING to probe optional files and pack entries.
/// Missing targets are not redirection failures; preserve the original result.
fn expected_existing_file_miss(disposition: u32, error: u32) -> bool {
    disposition == 3 && matches!(error, 2 | 3)
}

const FILE_ATTRIBUTE_DIRECTORY_BIT: u32 = 0x10;
const FILE_FLAG_BACKUP_SEMANTICS_BIT: u32 = 0x0200_0000;

fn path_kind_for_diagnostics(path: PCWSTR) -> &'static str {
    let trampoline = ORIGINAL_GET_FILE_ATTRIBUTES_W.load(Ordering::Acquire);
    if trampoline == 0 || path.is_null() {
        return "unknown";
    }
    let original: unsafe extern "system" fn(PCWSTR) -> u32 = unsafe { mem::transmute(trampoline) };
    let attributes = unsafe { original(path) };
    if attributes == u32::MAX {
        let error = unsafe { GetLastError() }.0;
        return if matches!(error, 2 | 3) {
            "absent"
        } else if error == 5 {
            "access-denied"
        } else {
            "unknown"
        };
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY_BIT != 0 {
        "directory"
    } else {
        "file"
    }
}

fn opening_directory_as_file(disposition: u32, flags: Option<u32>, error: u32) -> bool {
    disposition == 3
        && error == 5
        && flags.is_some_and(|flags| flags & FILE_FLAG_BACKUP_SEMANTICS_BIT == 0)
}

fn log_redirected_create_result(
    api: &str,
    requested: PCWSTR,
    redirected: Option<&RedirectedWidePath>,
    creation_disposition: u32,
    desired_access: u32,
    flags_and_attributes: Option<u32>,
    result: HANDLE,
) -> HANDLE {
    let Some(redirected) = redirected else {
        return result;
    };

    let last_error = unsafe { GetLastError() };
    if result.is_invalid() {
        let details = format!(
            "api={} disposition={} access=0x{:08X} flags={} target={} win32_error={}",
            api,
            creation_disposition,
            desired_access,
            flags_and_attributes
                .map(|flags| format!("0x{flags:08X}"))
                .unwrap_or_else(|| "unknown".to_string()),
            redirected.path,
            last_error.0
        );
        if expected_existing_file_miss(creation_disposition, last_error.0) {
            logging::scoped_debug_message(
                "file-redirection",
                &format!("redirect open-existing probe missing {details}"),
            );
        } else if opening_directory_as_file(
            creation_disposition,
            flags_and_attributes,
            last_error.0,
        ) {
            // Opening a directory without FILE_FLAG_BACKUP_SEMANTICS fails
            // even without file redirection. Compare the original and target
            // kinds before treating ERROR_ACCESS_DENIED as a real regression.
            let source_kind = path_kind_for_diagnostics(requested);
            let target_kind = path_kind_for_diagnostics(PCWSTR(redirected.wide.as_ptr()));
            let kinds = format!("source_kind={source_kind} target_kind={target_kind}");
            if source_kind == "directory" && target_kind == "directory" {
                logging::scoped_debug_message(
                    "file-redirection",
                    &format!(
                        "directory opened without FILE_FLAG_BACKUP_SEMANTICS {details} {kinds}"
                    ),
                );
            } else {
                logging::scoped_warn_message(
                    "file-redirection",
                    &format!("redirect directory access discrepancy {details} {kinds}"),
                );
            }
        } else {
            logging::scoped_warn_message(
                "file-redirection",
                &format!("redirect create failed {details}"),
            );
        }
    } else {
        logging::scoped_debug_message(
            "file-redirection",
            &format!(
                "redirect create ok api={} disposition={} target={} handle=0x{:X}",
                api, creation_disposition, redirected.path, result.0 as usize
            ),
        );
    }
    unsafe { SetLastError(last_error) };
    result
}

unsafe extern "system" fn detour_create_file_w(
    filename: PCWSTR,
    desired_access: u32,
    share_mode: FILE_SHARE_MODE,
    security_attributes: *const SECURITY_ATTRIBUTES,
    creation_disposition: FILE_CREATION_DISPOSITION,
    flags_and_attributes: FILE_FLAGS_AND_ATTRIBUTES,
    template_file: HANDLE,
) -> HANDLE {
    let original: CreateFileWFn = mem::transmute(ORIGINAL_CREATE_FILE_W.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        filename,
        desired_access,
        share_mode,
        security_attributes,
        creation_disposition,
        flags_and_attributes,
        template_file
    );
    let redirected = redirect_pcwstr("CreateFileW", filename);
    prepare_redirect_parent("CreateFileW", redirected.as_ref(), creation_disposition.0);
    let result = original(
        redirected_pcwstr(filename, redirected.as_ref()),
        desired_access,
        share_mode,
        security_attributes,
        creation_disposition,
        flags_and_attributes,
        template_file,
    );
    log_redirected_create_result(
        "CreateFileW",
        filename,
        redirected.as_ref(),
        creation_disposition.0,
        desired_access,
        Some(flags_and_attributes.0),
        result,
    )
}

unsafe extern "system" fn detour_create_file_from_app_w(
    filename: PCWSTR,
    desired_access: u32,
    share_mode: u32,
    security_attributes: *const SECURITY_ATTRIBUTES,
    creation_disposition: u32,
    flags_and_attributes: u32,
    template_file: HANDLE,
) -> HANDLE {
    let original: CreateFileFromAppWFn =
        mem::transmute(ORIGINAL_CREATE_FILE_FROM_APP_W.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        filename,
        desired_access,
        share_mode,
        security_attributes,
        creation_disposition,
        flags_and_attributes,
        template_file
    );
    let redirected = redirect_pcwstr("CreateFileFromAppW", filename);
    prepare_redirect_parent(
        "CreateFileFromAppW",
        redirected.as_ref(),
        creation_disposition,
    );
    let result = original(
        redirected_pcwstr(filename, redirected.as_ref()),
        desired_access,
        share_mode,
        security_attributes,
        creation_disposition,
        flags_and_attributes,
        template_file,
    );
    log_redirected_create_result(
        "CreateFileFromAppW",
        filename,
        redirected.as_ref(),
        creation_disposition,
        desired_access,
        Some(flags_and_attributes),
        result,
    )
}

unsafe extern "system" fn detour_create_file2(
    filename: PCWSTR,
    desired_access: u32,
    share_mode: FILE_SHARE_MODE,
    creation_disposition: FILE_CREATION_DISPOSITION,
    create_ex_params: *const CREATEFILE2_EXTENDED_PARAMETERS,
) -> HANDLE {
    let original: CreateFile2Fn = mem::transmute(ORIGINAL_CREATE_FILE2.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        filename,
        desired_access,
        share_mode,
        creation_disposition,
        create_ex_params
    );
    let redirected = redirect_pcwstr("CreateFile2", filename);
    prepare_redirect_parent("CreateFile2", redirected.as_ref(), creation_disposition.0);
    let result = original(
        redirected_pcwstr(filename, redirected.as_ref()),
        desired_access,
        share_mode,
        creation_disposition,
        create_ex_params,
    );
    log_redirected_create_result(
        "CreateFile2",
        filename,
        redirected.as_ref(),
        creation_disposition.0,
        desired_access,
        None,
        result,
    )
}

unsafe extern "system" fn detour_create_file2_from_app_w(
    filename: PCWSTR,
    desired_access: u32,
    share_mode: u32,
    creation_disposition: u32,
    create_ex_params: *const CREATEFILE2_EXTENDED_PARAMETERS,
) -> HANDLE {
    let original: CreateFile2FromAppWFn =
        mem::transmute(ORIGINAL_CREATE_FILE2_FROM_APP_W.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        filename,
        desired_access,
        share_mode,
        creation_disposition,
        create_ex_params
    );
    let redirected = redirect_pcwstr("CreateFile2FromAppW", filename);
    prepare_redirect_parent(
        "CreateFile2FromAppW",
        redirected.as_ref(),
        creation_disposition,
    );
    let result = original(
        redirected_pcwstr(filename, redirected.as_ref()),
        desired_access,
        share_mode,
        creation_disposition,
        create_ex_params,
    );
    log_redirected_create_result(
        "CreateFile2FromAppW",
        filename,
        redirected.as_ref(),
        creation_disposition,
        desired_access,
        None,
        result,
    )
}

// The direct pass-through Win32 routes differ only in parameter layout and
// diagnostic suffixes. Declare a signature once for the detour, trampoline,
// and install table; leave create/open and NT-specific semantics explicit.
macro_rules! win32_path_routes {
    (@path_type $path:ident) => { PCWSTR };
    ($(
        $api:literal => $slot:ident, $detour:ident
        ($($path:ident : $suffix:literal),+ $(; $($arg:ident : $ty:ty),+)?)
        -> $result:ty;
    )+) => {
        $(
            static $slot: AtomicUsize = AtomicUsize::new(0);
            unsafe extern "system" fn $detour($($path: PCWSTR),+ $(, $($arg: $ty),+)?) -> $result {
                let original: unsafe extern "system" fn(
                    $(win32_path_routes!(@path_type $path)),+ $(, $($ty),+)?
                ) -> $result = mem::transmute($slot.load(Ordering::Acquire));
                guard_or_call_original!(original, $($path),+ $(, $($arg),+)?);
                $(
                    let $path = ($path, redirect_pcwstr(concat!($api,$suffix), $path));
                )+
                original($(redirected_pcwstr($path.0, $path.1.as_ref())),+ $(, $($arg),+)?)
            }
        )+
        unsafe fn install_win32_path_routes() -> usize {
            0 $(+ hook_kernel_export(s!($api), $api, $detour as *mut c_void, &$slot) as usize)+
        }
    };
}

win32_path_routes! {
    "CreateDirectoryW" => ORIGINAL_CREATE_DIRECTORY_W, detour_create_directory_w
        (pathname: ""; security_attributes: *const SECURITY_ATTRIBUTES) -> BOOL;
    "CreateDirectoryFromAppW" => ORIGINAL_CREATE_DIRECTORY_FROM_APP_W, detour_create_directory_from_app_w
        (pathname: ""; security_attributes: *const SECURITY_ATTRIBUTES) -> BOOL;
    "CreateDirectoryExW" => ORIGINAL_CREATE_DIRECTORY_EX_W, detour_create_directory_ex_w
        (template_directory: ".template", new_directory: ".new"; security_attributes: *const SECURITY_ATTRIBUTES) -> BOOL;
    "DeleteFileW" => ORIGINAL_DELETE_FILE_W, detour_delete_file_w
        (filename: "") -> BOOL;
    "DeleteFileFromAppW" => ORIGINAL_DELETE_FILE_FROM_APP_W, detour_delete_file_from_app_w
        (filename: "") -> BOOL;
    "RemoveDirectoryW" => ORIGINAL_REMOVE_DIRECTORY_W, detour_remove_directory_w
        (pathname: "") -> BOOL;
    "RemoveDirectoryFromAppW" => ORIGINAL_REMOVE_DIRECTORY_FROM_APP_W, detour_remove_directory_from_app_w
        (pathname: "") -> BOOL;
    "GetFileAttributesW" => ORIGINAL_GET_FILE_ATTRIBUTES_W, detour_get_file_attributes_w
        (filename: "") -> u32;
    "GetFileAttributesExW" => ORIGINAL_GET_FILE_ATTRIBUTES_EX_W, detour_get_file_attributes_ex_w
        (filename: ""; info_level: GET_FILEEX_INFO_LEVELS, file_information: *mut c_void) -> BOOL;
    "GetFileAttributesExFromAppW" => ORIGINAL_GET_FILE_ATTRIBUTES_EX_FROM_APP_W, detour_get_file_attributes_ex_from_app_w
        (filename: ""; info_level: GET_FILEEX_INFO_LEVELS, file_information: *mut c_void) -> BOOL;
    "FindFirstFileW" => ORIGINAL_FIND_FIRST_FILE_W, detour_find_first_file_w
        (filename: ""; find_file_data: *mut c_void) -> HANDLE;
    "FindFirstFileExW" => ORIGINAL_FIND_FIRST_FILE_EX_W, detour_find_first_file_ex_w
        (filename: ""; info_level: FINDEX_INFO_LEVELS, find_file_data: *mut c_void, search_op: FINDEX_SEARCH_OPS, search_filter: *const c_void, additional_flags: FIND_FIRST_EX_FLAGS) -> HANDLE;
    "FindFirstFileExFromAppW" => ORIGINAL_FIND_FIRST_FILE_EX_FROM_APP_W, detour_find_first_file_ex_from_app_w
        (filename: ""; info_level: FINDEX_INFO_LEVELS, find_file_data: *mut c_void, search_op: FINDEX_SEARCH_OPS, search_filter: *const c_void, additional_flags: u32) -> HANDLE;
    "MoveFileW" => ORIGINAL_MOVE_FILE_W, detour_move_file_w
        (source: ".source", target: ".target") -> BOOL;
    "MoveFileExW" => ORIGINAL_MOVE_FILE_EX_W, detour_move_file_ex_w
        (source: ".source", target: ".target"; flags: MOVE_FILE_FLAGS) -> BOOL;
    "MoveFileFromAppW" => ORIGINAL_MOVE_FILE_FROM_APP_W, detour_move_file_from_app_w
        (source: ".source", target: ".target") -> BOOL;
    "CopyFileW" => ORIGINAL_COPY_FILE_W, detour_copy_file_w
        (source: ".source", target: ".target"; fail_if_exists: BOOL) -> BOOL;
    "CopyFileFromAppW" => ORIGINAL_COPY_FILE_FROM_APP_W, detour_copy_file_from_app_w
        (source: ".source", target: ".target"; fail_if_exists: BOOL) -> BOOL;
    "ReplaceFileW" => ORIGINAL_REPLACE_FILE_W, detour_replace_file_w
        (replaced: ".replaced", replacement: ".replacement", backup: ".backup"; replace_flags: u32, exclude: *mut c_void, reserved: *mut c_void) -> BOOL;
    "SetFileAttributesW" => ORIGINAL_SET_FILE_ATTRIBUTES_W, detour_set_file_attributes_w
        (filename: ""; file_attributes: FILE_FLAGS_AND_ATTRIBUTES) -> BOOL;
    "SetFileAttributesFromAppW" => ORIGINAL_SET_FILE_ATTRIBUTES_FROM_APP_W, detour_set_file_attributes_from_app_w
        (filename: ""; file_attributes: FILE_FLAGS_AND_ATTRIBUTES) -> BOOL;
}

unsafe extern "system" fn detour_nt_create_file(
    file_handle: *mut HANDLE,
    desired_access: u32,
    object_attributes: *mut NtObjectAttributes,
    io_status_block: *mut c_void,
    allocation_size: *mut i64,
    file_attributes: u32,
    share_access: u32,
    create_disposition: u32,
    create_options: u32,
    ea_buffer: *mut c_void,
    ea_length: u32,
) -> NtStatus {
    let original: NtCreateFileFn = mem::transmute(ORIGINAL_NT_CREATE_FILE.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        file_handle,
        desired_access,
        object_attributes,
        io_status_block,
        allocation_size,
        file_attributes,
        share_access,
        create_disposition,
        create_options,
        ea_buffer,
        ea_length
    );
    let mut redirected = redirect_nt_object_attributes("NtCreateFile", object_attributes);
    let attributes = redirected
        .as_mut()
        .map(NtRedirectContext::object_attributes)
        .unwrap_or(object_attributes);
    original(
        file_handle,
        desired_access,
        attributes,
        io_status_block,
        allocation_size,
        file_attributes,
        share_access,
        create_disposition,
        create_options,
        ea_buffer,
        ea_length,
    )
}

unsafe extern "system" fn detour_nt_open_file(
    file_handle: *mut HANDLE,
    desired_access: u32,
    object_attributes: *mut NtObjectAttributes,
    io_status_block: *mut c_void,
    share_access: u32,
    open_options: u32,
) -> NtStatus {
    let original: NtOpenFileFn = mem::transmute(ORIGINAL_NT_OPEN_FILE.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        file_handle,
        desired_access,
        object_attributes,
        io_status_block,
        share_access,
        open_options
    );
    let mut redirected = redirect_nt_object_attributes("NtOpenFile", object_attributes);
    let attributes = redirected
        .as_mut()
        .map(NtRedirectContext::object_attributes)
        .unwrap_or(object_attributes);
    original(
        file_handle,
        desired_access,
        attributes,
        io_status_block,
        share_access,
        open_options,
    )
}

unsafe extern "system" fn detour_nt_delete_file(
    object_attributes: *mut NtObjectAttributes,
) -> NtStatus {
    let original: NtDeleteFileFn = mem::transmute(ORIGINAL_NT_DELETE_FILE.load(Ordering::Acquire));
    guard_or_call_original!(original, object_attributes);
    let mut redirected = redirect_nt_object_attributes("NtDeleteFile", object_attributes);
    original(
        redirected
            .as_mut()
            .map(NtRedirectContext::object_attributes)
            .unwrap_or(object_attributes),
    )
}

unsafe extern "system" fn detour_nt_query_attributes_file(
    object_attributes: *mut NtObjectAttributes,
    file_information: *mut c_void,
) -> NtStatus {
    let original: NtQueryAttributesFileFn =
        mem::transmute(ORIGINAL_NT_QUERY_ATTRIBUTES_FILE.load(Ordering::Acquire));
    guard_or_call_original!(original, object_attributes, file_information);
    let mut redirected = redirect_nt_object_attributes("NtQueryAttributesFile", object_attributes);
    original(
        redirected
            .as_mut()
            .map(NtRedirectContext::object_attributes)
            .unwrap_or(object_attributes),
        file_information,
    )
}

unsafe extern "system" fn detour_nt_query_full_attributes_file(
    object_attributes: *mut NtObjectAttributes,
    file_information: *mut c_void,
) -> NtStatus {
    let original: NtQueryAttributesFileFn =
        mem::transmute(ORIGINAL_NT_QUERY_FULL_ATTRIBUTES_FILE.load(Ordering::Acquire));
    guard_or_call_original!(original, object_attributes, file_information);
    let mut redirected =
        redirect_nt_object_attributes("NtQueryFullAttributesFile", object_attributes);
    original(
        redirected
            .as_mut()
            .map(NtRedirectContext::object_attributes)
            .unwrap_or(object_attributes),
        file_information,
    )
}

unsafe extern "system" fn detour_nt_set_information_file(
    file_handle: HANDLE,
    io_status_block: *mut c_void,
    file_information: *mut c_void,
    length: u32,
    file_information_class: u32,
) -> NtStatus {
    let original: NtSetInformationFileFn =
        mem::transmute(ORIGINAL_NT_SET_INFORMATION_FILE.load(Ordering::Acquire));
    guard_or_call_original!(
        original,
        file_handle,
        io_status_block,
        file_information,
        length,
        file_information_class
    );
    let redirected = redirect_nt_rename_information(
        "NtSetInformationFile.rename",
        file_information,
        length,
        file_information_class,
    );
    if let Some(mut redirected) = redirected {
        return original(
            file_handle,
            io_status_block,
            redirected.as_mut_ptr().cast(),
            redirected.len() as u32,
            file_information_class,
        );
    }
    original(
        file_handle,
        io_status_block,
        file_information,
        length,
        file_information_class,
    )
}

fn redirect_pcwstr(api: &str, path: PCWSTR) -> Option<RedirectedWidePath> {
    if path.is_null() {
        return None;
    }

    let requested = unsafe { path.to_string().ok()? };
    let redirected = REDIRECTION_STATE
        .get()?
        .redirect_path_impl(&requested, true)?;
    log_redirect(api, &requested, &redirected.path);
    Some(redirected.into_wide())
}

fn redirected_pcwstr(original: PCWSTR, redirected: Option<&RedirectedWidePath>) -> PCWSTR {
    redirected
        .map(|path| PCWSTR::from_raw(path.wide.as_ptr()))
        .unwrap_or(original)
}

unsafe fn redirect_nt_object_attributes(
    api: &str,
    object_attributes: *mut NtObjectAttributes,
) -> Option<NtRedirectContext> {
    let attributes = object_attributes.as_ref()?;
    if !attributes.root_directory.0.is_null() || attributes.object_name.is_null() {
        return None;
    }
    let unicode = attributes.object_name.as_ref()?;
    if unicode.buffer.is_null() || unicode.length == 0 || unicode.length % 2 != 0 {
        return None;
    }
    let unit_count = usize::from(unicode.length) / 2;
    let requested =
        String::from_utf16(std::slice::from_raw_parts(unicode.buffer, unit_count)).ok()?;
    let redirected = REDIRECTION_STATE
        .get()?
        .redirect_absolute_path(&requested)?;
    let mut wide: Vec<u16> = redirected.encode_utf16().collect();
    let byte_len = wide.len().checked_mul(2)?;
    let length = u16::try_from(byte_len).ok()?;
    log_redirect(api, &requested, &redirected);

    let mut attributes_copy = *attributes;
    attributes_copy.object_name = std::ptr::null_mut();
    Some(NtRedirectContext {
        wide: mem::take(&mut wide),
        unicode: NtUnicodeString {
            length,
            maximum_length: length,
            buffer: std::ptr::null_mut(),
        },
        attributes: attributes_copy,
    })
}

unsafe fn redirect_nt_rename_information(
    api: &str,
    file_information: *mut c_void,
    length: u32,
    file_information_class: u32,
) -> Option<Vec<u8>> {
    const FILE_RENAME_INFORMATION_CLASS: u32 = 10;
    const FILE_RENAME_INFORMATION_EX_CLASS: u32 = 65;
    const RENAME_NAME_OFFSET_X64: usize = 20;

    if file_information_class != FILE_RENAME_INFORMATION_CLASS
        && file_information_class != FILE_RENAME_INFORMATION_EX_CLASS
    {
        return None;
    }
    if file_information.is_null() || (length as usize) < RENAME_NAME_OFFSET_X64 {
        return None;
    }

    let bytes = std::slice::from_raw_parts(file_information.cast::<u8>(), length as usize);
    let root_directory = std::ptr::read_unaligned(bytes.as_ptr().add(8).cast::<usize>());
    if root_directory != 0 {
        return None;
    }
    let name_length = std::ptr::read_unaligned(bytes.as_ptr().add(16).cast::<u32>()) as usize;
    if name_length == 0
        || name_length % 2 != 0
        || RENAME_NAME_OFFSET_X64.checked_add(name_length)? > bytes.len()
    {
        return None;
    }

    let name_bytes = &bytes[RENAME_NAME_OFFSET_X64..RENAME_NAME_OFFSET_X64 + name_length];
    let mut name_units = Vec::with_capacity(name_length / 2);
    for chunk in name_bytes.chunks_exact(2) {
        name_units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    let requested = String::from_utf16(&name_units).ok()?;
    let redirected = REDIRECTION_STATE
        .get()?
        .redirect_absolute_path(&requested)?;
    log_redirect(api, &requested, &redirected);

    let redirected_units: Vec<u16> = redirected.encode_utf16().collect();
    let redirected_name_length = redirected_units.len().checked_mul(2)?;
    let total_length = RENAME_NAME_OFFSET_X64.checked_add(redirected_name_length)?;
    let mut output = vec![0u8; total_length];
    output[..RENAME_NAME_OFFSET_X64].copy_from_slice(&bytes[..RENAME_NAME_OFFSET_X64]);
    output[16..20].copy_from_slice(&(redirected_name_length as u32).to_le_bytes());
    for (index, unit) in redirected_units.iter().enumerate() {
        let offset = RENAME_NAME_OFFSET_X64 + index * 2;
        output[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
    }
    Some(output)
}

fn log_redirect(api: &str, source: &str, target: &str) {
    let index = REDIRECT_LOG_COUNT.fetch_add(1, Ordering::Relaxed);
    if index < REDIRECT_LOG_LIMIT {
        logging::scoped_debug_message(
            "file-redirection",
            &format!(
                "redirect seq={} api={} source={} target={}",
                index + 1,
                api,
                source,
                target
            ),
        );
    } else if index == REDIRECT_LOG_LIMIT {
        logging::scoped_warn_message(
            "file-redirection",
            &format!(
                "redirect detail log limit reached ({REDIRECT_LOG_LIMIT}); further redirect events are suppressed"
            ),
        );
    }
}

fn wide_null(path: &str) -> Vec<u16> {
    std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PackFixture(PathBuf);

    impl PackFixture {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "bloader-redirect-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn config(&self, target: &Path) -> Config {
            let mut config = Config::default();
            config
                .file_redirections
                .push(crate::config::FileRedirectionConfig {
                    source: r"data\skin_packs\vanilla".into(),
                    target: target.to_string_lossy().into_owned(),
                    kind: Some("directory".into()),
                });
            config
        }

        fn state(&self, config: &Config) -> RedirectionState {
            RedirectionState::from_config(config, &self.0)
        }
    }

    impl Drop for PackFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn namespace_join_keeps_exact_unc_prefix_and_suffix() {
        use WindowsNamespace::{Extended, None, Nt};
        let targets = [r"C:\", r"D:\Games\数据", r"\\server\share", r"\\", r"\", ""];
        let suffixes = [r"\folder\文件", r"\\server\share", r"\", "", "x"];
        for namespace in [None, Extended, Nt] {
            for target in targets {
                for suffix in suffixes {
                    let joined = format!("{target}{suffix}");
                    let expected = match namespace {
                        None => joined,
                        Extended if joined.starts_with(r"\\") => {
                            format!(r"\\?\UNC\{}", joined.trim_start_matches('\\'))
                        }
                        Extended => format!(r"\\?\{joined}"),
                        Nt if joined.starts_with(r"\\") => {
                            format!(r"\??\UNC\{}", joined.trim_start_matches('\\'))
                        }
                        Nt => format!(r"\??\{joined}"),
                    };
                    assert_eq!(apply_windows_namespace(namespace, target, suffix), expected);
                }
            }
        }
    }
    #[test]
    fn audit_destination_tracks_isolation_without_creating_directories() {
        let game = Path::new(r"C:\BLoader-preflight-fixture");
        let mut config = Config::default();
        let Some(appdata) = env::var_os("APPDATA") else {
            return;
        };
        let edition = "Minecraft Bedrock Preview";
        assert_eq!(
            audit_root(&config, game, edition),
            Some(PathBuf::from(appdata).join(edition))
        );
        config.enable_redirection = true;
        assert_eq!(
            audit_root(&config, game, edition),
            Some(game.join("Minecraft Bedrock"))
        );
        config.redirection_root = "Custom".into();
        assert_eq!(
            audit_root(&config, game, edition),
            Some(game.join("Custom"))
        );
    }

    fn state_with_rule(source: &str, target: &str) -> RedirectionState {
        let rules = vec![
            RuntimeRule::from_config(Path::new(r"C:\Games\Minecraft"), source, target, true)
                .unwrap(),
        ];
        RedirectionState::new(PathBuf::from(r"C:\Games\Minecraft"), rules)
    }

    #[test]
    fn directory_open_without_backup_semantics_is_a_specific_case() {
        assert!(opening_directory_as_file(3, Some(0x80), 5));
        assert!(!opening_directory_as_file(3, Some(0x0200_0080), 5));
        assert!(!opening_directory_as_file(3, None, 5));
        assert!(!opening_directory_as_file(3, Some(0x80), 32));
        assert!(!opening_directory_as_file(4, Some(0x80), 5));
    }

    #[test]
    fn open_existing_absence_is_debug_but_real_failures_remain_warnings() {
        assert!(expected_existing_file_miss(3, 2));
        assert!(expected_existing_file_miss(3, 3));
        assert!(!expected_existing_file_miss(3, 5)); // ACCESS_DENIED
        assert!(!expected_existing_file_miss(3, 32)); // SHARING_VIOLATION
        assert!(!expected_existing_file_miss(1, 2)); // CREATE_NEW
        assert!(!expected_existing_file_miss(2, 3)); // CREATE_ALWAYS
        assert!(!expected_existing_file_miss(4, 3)); // OPEN_ALWAYS
        assert!(!expected_existing_file_miss(5, 2)); // TRUNCATE_EXISTING
    }

    #[test]
    fn create_parent_policy_only_allows_create_dispositions() {
        assert!(creation_disposition_creates(1)); // CREATE_NEW
        assert!(creation_disposition_creates(2)); // CREATE_ALWAYS
        assert!(creation_disposition_creates(4)); // OPEN_ALWAYS
        assert!(!creation_disposition_creates(3)); // OPEN_EXISTING
        assert!(!creation_disposition_creates(5)); // TRUNCATE_EXISTING
    }

    #[test]
    fn redirects_exact_directory() {
        let state = state_with_rule(r"data\skin_packs\vanilla", r"C:\BMCBL\skin_packs\custom");
        assert_eq!(
            state.redirect_path(r"C:\Games\Minecraft\data\skin_packs\vanilla"),
            Some(r"C:\BMCBL\skin_packs\custom".to_string())
        );
    }

    #[test]
    fn redirects_child_path_and_preserves_nt_namespace() {
        let state = state_with_rule(
            r"C:\Games\Minecraft\data\skin_packs\vanilla",
            r"C:\BMCBL\skin_packs\custom",
        );
        assert_eq!(
            state.redirect_path(r"\??\C:\Games\Minecraft\data\skin_packs\vanilla\skins.json"),
            Some(r"\??\C:\BMCBL\skin_packs\custom\skins.json".to_string())
        );
    }

    #[test]
    fn redirects_child_path_and_preserves_extended_namespace() {
        let state = state_with_rule(
            r"C:\Games\Minecraft\data\skin_packs\vanilla",
            r"C:\BMCBL\skin_packs\custom",
        );
        assert_eq!(
            state.redirect_path(r"\\?\C:\Games\Minecraft\data\skin_packs\vanilla\skins.json"),
            Some(r"\\?\C:\BMCBL\skin_packs\custom\skins.json".to_string())
        );
    }

    #[test]
    fn canonicalization_resolves_dot_segments_before_matching() {
        let state = state_with_rule(
            r"C:\Games\Minecraft\data\skin_packs\vanilla",
            r"C:\BMCBL\skin_packs\custom",
        );
        assert_eq!(
            state.redirect_path(r"C:\Games\Minecraft\data\skin_packs\temp\..\vanilla\.\skins.json"),
            Some(r"C:\BMCBL\skin_packs\custom\skins.json".to_string())
        );
    }

    #[test]
    fn does_not_redirect_sibling_prefix() {
        let state = state_with_rule(
            r"C:\Games\Minecraft\data\skin_packs\vanilla",
            r"C:\BMCBL\skin_packs\custom",
        );
        assert_eq!(
            state.redirect_path(r"C:\Games\Minecraft\data\skin_packs\vanilla_plus\skins.json"),
            None
        );
    }

    #[test]
    fn longest_rule_wins_for_overlapping_sources() {
        let rules = vec![
            RuntimeRule::from_config(
                Path::new(r"C:\Games\Minecraft"),
                r"C:\Games\Minecraft\data",
                r"C:\Broad",
                true,
            )
            .unwrap(),
            RuntimeRule::from_config(
                Path::new(r"C:\Games\Minecraft"),
                r"C:\Games\Minecraft\data\skin_packs\vanilla",
                r"C:\Specific",
                true,
            )
            .unwrap(),
        ];
        let state = RedirectionState::new(PathBuf::from(r"C:\Games\Minecraft"), rules);
        assert_eq!(
            state.redirect_path(r"C:\Games\Minecraft\data\skin_packs\vanilla\skins.json"),
            Some(r"C:\Specific\skins.json".to_string())
        );
    }

    #[test]
    fn indexed_and_linear_routes_are_identical_for_overlapping_and_mixed_paths() {
        let root = PathBuf::from(r"C:\Base");
        let mut rules = vec![
            (r"C:\Base\游戏", r"C:\One", true),
            (r"C:\Base\游戏\cache", r"C:\Two", false),
            (r"C:\Base\游戏\cache\packs", r"\\?\C:\Three", true),
            (r"C:\base\游戏\CACHE\PACKS", r"C:\IgnoreDuplicate", true),
            (r"\\server\share\packs", r"\\mirror\share\mods", true),
            (r"F:\", r"C:\DriveRoot", true),
        ];
        let mut extra = Vec::new();
        for n in 0..27 {
            extra.push(format!(r"C:\Base\游戏\Extra{n:03}"));
        }
        rules.extend(extra.iter().map(|p| (p.as_str(), r"D:\Extra", true)));
        let mut state = RedirectionState::new(
            root.clone(),
            rules
                .into_iter()
                .map(|(from, to, directory)| {
                    RuntimeRule::from_config(&root, from, to, directory).unwrap()
                })
                .collect(),
        );
        let index = state.index.take().unwrap();
        let inputs = [
            r"C:\BASE\游戏\CACHE",
            r"C:\Base\游戏\Cache\item.json",
            r"C:\Base\游戏\cache\packs\asset.png",
            r"\\?\C:\Base\游戏\X\..\cache\packs\.\asset.png",
            r"\??\UNC\Server\Share\Packs\item.json",
            r" 游戏/cache/packs/../caves.xml ",
            r"\??\C:\Base\\游戏\asset",
            r"F:\",
            r"F:\Game\data.bin",
            r"\\Server\Share\packs-not\item.json",
            r"C:\base\游戏\x",
            r"C:drive-relative",
            r"\root-relative",
            r"\\?\c:\BASE\游戏Extra\unknown.dat",
        ];
        let linear = inputs
            .iter()
            .map(|p| (state.redirect_path(p), state.redirect_absolute_path(p)))
            .collect::<Vec<_>>();
        state.index = Some(index);
        assert_eq!(
            linear,
            inputs
                .iter()
                .map(|p| (state.redirect_path(p), state.redirect_absolute_path(p)))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn premium_cache_is_regular_game_data_not_a_cosmetics_override() {
        // The official game owns premium_cache. Isolating the game's data
        // root may relocate it, but the path mapper must not synthesize,
        // rewrite, special-case or open cache entries for the Cosmetics Hook.
        let state = state_with_rule(
            r"C:\Users\Tester\AppData\Roaming\Minecraft Bedrock",
            r"C:\BMCBL\versions\26.40\Minecraft Bedrock",
        );
        for name in ["persona", "skin_packs"] {
            let original =
                format!(r"C:\Users\Tester\AppData\Roaming\Minecraft Bedrock\premium_cache\{name}");
            let expected =
                format!(r"C:\BMCBL\versions\26.40\Minecraft Bedrock\premium_cache\{name}");
            assert_eq!(state.redirect_path(&original), Some(expected));
        }
    }

    #[test]
    fn disabled_data_root_redirection_does_not_touch_official_cache() {
        let config = Config::default();
        assert!(!config.enable_redirection);
        let state = RedirectionState::from_config(&config, Path::new(r"C:\BMCBL\versions\26.40"));
        assert!(state.rules.is_empty());
        assert_eq!(
            state.redirect_path(
                r"C:\Users\Tester\AppData\Roaming\Minecraft Bedrock\premium_cache\persona"
            ),
            None
        );
    }

    #[test]
    fn custom_rules_do_not_require_data_root_redirection() {
        let fixture = PackFixture::new();
        let pack = fixture.0.join("custom");
        std::fs::create_dir(&pack).unwrap();
        std::fs::write(pack.join("manifest.json"), r#"{"format_version":1}"#).unwrap();
        let config = fixture.config(&pack);
        assert!(!config.enable_redirection);
        let state = fixture.state(&config);
        assert_eq!(state.rules.len(), 1);
        assert_eq!(
            state.redirect_path(r"data\skin_packs\vanilla\skins.json"),
            Some(pack.join("skins.json").to_string_lossy().into_owned())
        );
    }

    #[test]
    fn missing_skin_pack_does_not_create_a_directory_even_with_legacy_rule() {
        let fixture = PackFixture::new();
        let pack = fixture.0.join("skin_packs").join("skinpack (56)");
        let mut config = fixture.config(&pack);
        // Absolute, alternate-slash, normalized source forms also use the
        // existing-only policy (including an old installation path).
        config.file_redirections[0].source = r"C:/OldGame/data/SKIN_PACKS/temp/../vanilla/".into();
        config.vanilla_skin_pack_redirect = Some(pack.to_string_lossy().into_owned());
        let state = fixture.state(&config);
        assert!(state.rules.is_empty());
        prepare_rule_targets(&state);
        assert!(!pack.exists());
        assert!(!pack.parent().unwrap().exists());
        assert!(
            state
                .redirect_path(r"C:\OldGame\data\skin_packs\vanilla\manifest.json")
                .is_none()
        );
    }

    #[test]
    fn skin_pack_needs_nonempty_valid_manifest_but_preserves_placeholders() {
        let fixture = PackFixture::new();
        let pack = fixture.0.join("skinpack");
        std::fs::create_dir(&pack).unwrap();
        let manifest = pack.join("manifest.json");
        let config = fixture.config(&pack);
        assert!(fixture.state(&config).rules.is_empty());
        for invalid in [
            "",
            " \r\n",
            "\u{feff} // comment only\n",
            "{}",
            "[]",
            "{broken",
        ] {
            std::fs::write(&manifest, invalid).unwrap();
            let state = fixture.state(&config);
            assert!(
                state.rules.is_empty(),
                "unexpected redirect for {invalid:?}"
            );
            prepare_rule_targets(&state);
            assert_eq!(std::fs::read_to_string(&manifest).unwrap(), invalid);
        }
        let valid = "\u{feff} /*pack*/ {\"format_version\":1,\"name\":\"// literal\"}";
        std::fs::write(&manifest, valid).unwrap();
        let state = fixture.state(&config);
        assert_eq!(state.rules.len(), 1);
        prepare_rule_targets(&state);
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), valid);
    }

    #[test]
    fn removed_skin_pack_is_not_recreated_by_startup_or_previously_mapped_file() {
        let fixture = PackFixture::new();
        let pack = fixture.0.join("custom");
        std::fs::create_dir(&pack).unwrap();
        let manifest = pack.join("manifest.json");
        std::fs::write(&manifest, r#"{"format_version":1}"#).unwrap();
        let state = fixture.state(&fixture.config(&pack));
        let source = r"data\skin_packs\vanilla\textures\skin.png";
        // Even an open/create already mapped before the target disappears
        // cannot cause BLoader to provision the missing parent directory.
        let mapped = state.redirect_path_impl(source, true).unwrap().into_wide();
        assert!(!mapped.auto_create_parent);
        prepare_redirect_parent("fixture", Some(&mapped), 4);
        assert!(!pack.join("textures").exists());
        std::fs::remove_file(&manifest).unwrap();
        std::fs::remove_dir(&pack).unwrap();
        prepare_rule_targets(&state);
        prepare_redirect_parent("fixture", Some(&mapped), 4);
        assert!(!pack.exists());
        assert!(state.redirect_path(source).is_none());
        assert!(
            state
                .redirect_absolute_path(&fixture.0.join(source).to_string_lossy())
                .is_none()
        );
    }

    #[test]
    fn ordinary_data_roots_and_custom_file_parents_are_still_prepared() {
        let fixture = PackFixture::new();
        let pack = fixture.0.join("missing-pack");
        let mut config = fixture.config(&pack);
        config.enable_redirection = true;
        let data_root = fixture.0.join("isolated");
        config.redirection_root = data_root.to_string_lossy().into_owned();
        let output = fixture.0.join("output").join("data.json");
        config
            .file_redirections
            .push(crate::config::FileRedirectionConfig {
                source: "data.json".into(),
                target: output.to_string_lossy().into_owned(),
                kind: Some("file".into()),
            });
        let state = fixture.state(&config);
        prepare_rule_targets(&state);
        assert!(data_root.is_dir());
        assert!(output.parent().unwrap().is_dir());
        assert!(!output.exists());
        assert!(!pack.exists());
        let mapped = state
            .redirect_path_impl("data.json", true)
            .unwrap()
            .into_wide();
        assert!(mapped.auto_create_parent);
        std::fs::remove_dir(output.parent().unwrap()).unwrap();
        prepare_redirect_parent("fixture", Some(&mapped), 4);
        assert!(output.parent().unwrap().is_dir());
    }
}
