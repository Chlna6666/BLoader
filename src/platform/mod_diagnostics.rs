use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use aho_corasick::AhoCorasick;
use chrono::Local;
use serde::Serialize;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::Threading::GetCurrentThreadId;

use crate::platform::logging;

#[derive(Clone, Debug, Serialize)]
pub struct ModIdentity {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub kind: String,
    pub dll_path: String,
    pub aliases: Vec<String>,
    pub module_handle: Option<String>,
    pub state: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct LifecycleEvent {
    pub sequence: u64,
    pub timestamp: String,
    pub thread_id: u32,
    pub mod_id: String,
    pub mod_name: String,
    pub phase: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
struct ActiveScope {
    token: u64,
    identity: ModIdentity,
    phase: String,
    thread_id: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct ActiveScopeSnapshot {
    pub identity: ModIdentity,
    pub phase: String,
    pub thread_id: u32,
}

pub struct ModScopeGuard {
    token: u64,
}

#[derive(Default)]
struct Registry {
    entries: Vec<ModIdentity>,
    by_path: HashMap<String, usize>,
    owners: Option<Owners>,
}

struct Owners {
    exact: HashMap<String, (usize, bool)>,
    body: Option<(AhoCorasick, Vec<Option<usize>>)>,
}

impl Owners {
    fn build(mods: &[ModIdentity]) -> Self {
        let mut exact = HashMap::<String, (usize, bool)>::new();
        for (i, m) in mods.iter().enumerate() {
            for alias in &m.aliases {
                exact
                    .entry(alias.to_ascii_lowercase())
                    .and_modify(|(first, ambiguous)| *ambiguous |= *first != i)
                    .or_insert((i, false));
            }
        }
        let body =
            if exact.len() <= 16_384 && exact.keys().map(String::len).sum::<usize>() <= 2 << 20 {
                let (patterns, owners): (Vec<_>, Vec<_>) = exact
                    .iter()
                    .filter(|(alias, _)| alias.len() >= 4)
                    .map(|(alias, &(i, ambiguous))| (alias, (!ambiguous).then_some(i)))
                    .unzip();
                AhoCorasick::builder()
                    .ascii_case_insensitive(true)
                    .build(patterns)
                    .ok()
                    .map(|re| (re, owners))
            } else {
                None
            };
        Self { exact, body }
    }

    fn resolve(&self, mods: &[ModIdentity], line: &str) -> Option<usize> {
        if let Some(prefix) = bracket_prefix(line).or_else(|| token_prefix(line)) {
            if mods.first().is_some_and(|m| {
                m.aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(prefix))
            }) {
                return Some(0);
            }
            let text = if prefix.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Owned(prefix.to_ascii_lowercase())
            } else {
                Cow::Borrowed(prefix)
            };
            if let Some(&(i, _)) = self.exact.get(text.as_ref()) {
                return Some(i);
            }
        }
        let Some((re, owners)) = &self.body else {
            // Preserve ownership semantics for exceptionally large registries.
            let lower = line.to_ascii_lowercase();
            let mut candidates = mods.iter().enumerate().filter(|(_, m)| {
                m.aliases
                    .iter()
                    .any(|alias| alias.len() >= 4 && lower.contains(&alias.to_ascii_lowercase()))
            });
            let (i, _) = candidates.next()?;
            return candidates.next().is_none().then_some(i);
        };
        let mut single = None;
        // Must include overlapping aliases: two different owners remain
        // ambiguous even when one Mod name contains the other.
        for found in re.find_overlapping_iter(line) {
            let i = owners[found.pattern().as_usize()]?;
            if single.is_some_and(|previous| previous != i) {
                return None;
            }
            single = Some(i);
        }
        single
    }
}

impl Registry {
    fn push(&mut self, key: String, identity: ModIdentity) {
        self.by_path.insert(key, self.entries.len());
        self.entries.push(identity);
        self.owners = None;
    }

    fn resolve_output(&mut self, line: &str) -> Option<&ModIdentity> {
        let index = self
            .owners
            .get_or_insert_with(|| Owners::build(&self.entries))
            .resolve(&self.entries, line)?;
        self.entries.get(index)
    }
}

static MODS: OnceLock<Mutex<Registry>> = OnceLock::new();
static EVENTS: OnceLock<Mutex<VecDeque<LifecycleEvent>>> = OnceLock::new();
static ACTIVE_SCOPES: OnceLock<Mutex<Vec<ActiveScope>>> = OnceLock::new();
static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static NEXT_SCOPE_TOKEN: AtomicU64 = AtomicU64::new(1);

fn mods() -> &'static Mutex<Registry> {
    MODS.get_or_init(|| Mutex::new(Registry::default()))
}

fn events() -> &'static Mutex<VecDeque<LifecycleEvent>> {
    EVENTS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn active_scopes() -> &'static Mutex<Vec<ActiveScope>> {
    ACTIVE_SCOPES.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn default_aliases(id: &str, name: &str, dll_path: &Path, extra: &[String]) -> Vec<String> {
    let values = [
        Some(id),
        Some(name),
        dll_path.file_stem().and_then(|value| value.to_str()),
    ]
    .into_iter()
    .flatten()
    .chain(extra.iter().map(String::as_str));

    if extra.len() >= 96 {
        // Only construct the hash index after accumulating enough distinct
        // aliases; long manifests with repeated aliases use the simple scan.
        let key = |value: &str| -> String { value.to_ascii_lowercase() };
        let mut aliases: Vec<&str> = Vec::new();
        let mut seen: Option<HashSet<String>> = None;
        for value in values.map(str::trim).filter(|value| !value.is_empty()) {
            let duplicate = if let Some(index) = &mut seen {
                !index.insert(key(value))
            } else {
                aliases.iter().any(|existing| existing.eq_ignore_ascii_case(value))
            };
            if !duplicate {
                aliases.push(value);
                if aliases.len() == 64 {
                    seen = Some(aliases.iter().map(|value| key(value)).collect());
                }
            }
        }
        return aliases.into_iter().map(str::to_owned).collect();
    }

    let mut aliases = Vec::new();
    for value in values {
        let normalized = value.trim();
        if normalized.is_empty()
            || aliases.iter().any(|existing: &String| existing.eq_ignore_ascii_case(normalized))
        {
            continue;
        }
        aliases.push(normalized.to_string());
    }
    aliases
}

pub fn register_discovered(
    id: impl Into<String>,
    name: impl Into<String>,
    version: Option<String>,
    kind: impl Into<String>,
    dll_path: &Path,
    aliases: Vec<String>,
) -> ModIdentity {
    let id = id.into();
    let name = name.into();
    let kind = kind.into();
    let canonical = canonical_text(dll_path);
    let key = path_key(&canonical);
    let aliases = default_aliases(&id, &name, dll_path, &aliases);
    let mut registry = mods().lock().unwrap_or_else(|error| error.into_inner());

    if let Some(&i) = registry.by_path.get(&key) {
        if registry.entries[i].aliases != aliases {
            registry.owners = None;
        }
        let existing = &mut registry.entries[i];
        existing.id = id;
        existing.name = name;
        existing.version = version;
        existing.kind = kind;
        existing.aliases = aliases;
        return existing.clone();
    }

    let identity = ModIdentity {
        id,
        name,
        version,
        kind,
        dll_path: canonical,
        aliases,
        module_handle: None,
        state: "discovered".to_string(),
    };
    registry.push(key, identity.clone());
    drop(registry);
    record_lifecycle(&identity, "discovered", "manifest accepted");
    identity
}

pub fn mark_loading(identity: &ModIdentity, phase: &str) {
    update_identity(identity, None, "loading");
    record_lifecycle(identity, "load_begin", phase);
}

pub fn mark_loaded(identity: &ModIdentity, module: usize, phase: &str) -> ModIdentity {
    let updated = update_identity(identity, Some(format!("0x{module:X}")), "loaded");
    record_lifecycle(&updated, "load_success", phase);
    updated
}

pub fn mark_delegated(identity: &ModIdentity, owner: &str) {
    let updated = update_identity(identity, None, "delegated");
    record_lifecycle(&updated, "delegated", &format!("owner={owner}"));
}

pub fn mark_failed(identity: &ModIdentity, phase: &str, detail: &str) {
    update_identity(identity, None, "failed");
    record_lifecycle(identity, "load_failed", &format!("{phase}: {detail}"));
}

pub fn mark_crashed(identity: &ModIdentity, phase: &str, detail: &str) {
    let updated = update_identity(identity, None, "crashed");
    record_lifecycle(&updated, "crash", &format!("{phase}: {detail}"));
}

fn update_identity(
    identity: &ModIdentity,
    module_handle: Option<String>,
    state: &str,
) -> ModIdentity {
    let key = path_key(&identity.dll_path);
    let mut registry = mods().lock().unwrap_or_else(|error| error.into_inner());
    if let Some(&i) = registry.by_path.get(&key) {
        let existing = &mut registry.entries[i];
        if module_handle.is_some() {
            existing.module_handle = module_handle;
        }
        existing.state = state.to_string();
        return existing.clone();
    }

    let mut inserted = identity.clone();
    inserted.module_handle = module_handle;
    inserted.state = state.to_string();
    registry.push(key, inserted.clone());
    inserted
}

pub fn enter_scope(identity: &ModIdentity, phase: impl Into<String>) -> ModScopeGuard {
    let token = NEXT_SCOPE_TOKEN.fetch_add(1, Ordering::Relaxed);
    let phase = phase.into();
    let thread_id = unsafe { GetCurrentThreadId() };
    active_scopes()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(ActiveScope {
            token,
            identity: identity.clone(),
            phase: phase.clone(),
            thread_id,
        });
    record_lifecycle(identity, "scope_enter", &phase);
    ModScopeGuard { token }
}

pub fn with_scope<T>(identity: &ModIdentity, phase: impl Into<String>, f: impl FnOnce() -> T) -> T {
    let _guard = enter_scope(identity, phase);
    f()
}

impl Drop for ModScopeGuard {
    fn drop(&mut self) {
        let removed = {
            let mut scopes = active_scopes()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            scopes
                .iter()
                .position(|scope| scope.token == self.token)
                .map(|index| scopes.remove(index))
        };
        if let Some(scope) = removed {
            record_lifecycle(&scope.identity, "scope_exit", &scope.phase);
        }
    }
}

pub fn active_scope_for_thread(thread_id: u32) -> Option<ActiveScopeSnapshot> {
    let scopes = active_scopes().try_lock().ok()?;
    scopes
        .iter()
        .rev()
        .find(|scope| scope.thread_id == thread_id)
        .or_else(|| (scopes.len() == 1).then(|| &scopes[0]))
        .map(|scope| ActiveScopeSnapshot {
            identity: scope.identity.clone(),
            phase: scope.phase.clone(),
            thread_id: scope.thread_id,
        })
}

pub fn all_mods() -> Vec<ModIdentity> {
    mods()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .clone()
}

pub fn ready_ids() -> HashSet<String> {
    mods()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .iter()
        .filter(|m| m.state == "loaded")
        .flat_map(|m| [m.id.to_ascii_lowercase(), m.name.to_ascii_lowercase()])
        .collect()
}

pub fn active_identity() -> Option<ModIdentity> {
    let scopes = active_scopes()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if scopes.len() == 1 {
        return scopes.first().map(|scope| scope.identity.clone());
    }
    if scopes.is_empty() {
        return None;
    }

    let current_thread = unsafe { GetCurrentThreadId() };
    let mut matching = scopes
        .iter()
        .filter(|scope| scope.thread_id == current_thread);
    let first = matching.next()?;
    matching.next().is_none().then(|| first.identity.clone())
}

pub fn active_context_text() -> String {
    let Ok(scopes) = active_scopes().try_lock() else {
        return "<active-scope-lock-unavailable>".to_string();
    };
    format_active_context(&scopes)
}

fn format_active_context(scopes: &[ActiveScope]) -> String {
    if scopes.is_empty() {
        return "<none>".to_string();
    }
    let mut text = String::with_capacity(scopes.len().saturating_mul(96).min(256 * 1024));
    for (index, scope) in scopes.iter().enumerate() {
        if index != 0 {
            text.push_str(" | ");
        }
        let _ = write!(
            text,
            "{} ({}) phase={} thread={}",
            scope.identity.name, scope.identity.id, scope.phase, scope.thread_id,
        );
    }
    text
}

pub fn resolve_output_owner(line: &str) -> Option<ModIdentity> {
    active_identity().or_else(|| {
        mods()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .resolve_output(line)
            .cloned()
    })
}

pub fn find_by_name(name: &str) -> Option<ModIdentity> {
    mods()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .iter()
        .find(|identity| {
            identity.name.eq_ignore_ascii_case(name)
                || identity.id.eq_ignore_ascii_case(name)
                || identity
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(name))
        })
        .cloned()
}

pub fn find_by_module_path(path: &str) -> Option<ModIdentity> {
    let registry = mods().try_lock().ok()?;
    registry
        .entries
        .get(*registry.by_path.get(&path_key(path))?)
        .cloned()
}

pub fn identify_address(address: usize) -> Option<ModIdentity> {
    if address == 0 {
        return None;
    }
    unsafe {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        if VirtualQuery(
            Some(address as *const _),
            &mut info,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        ) == 0
        {
            return None;
        }
        let module = HMODULE(info.AllocationBase);
        if module.is_invalid() {
            return None;
        }
        let path = crate::platform::utils::get_module_path(module.0 as usize);
        find_by_module_path(&canonical_text(&path))
    }
}

pub fn first_identity_for_addresses(addresses: &[usize]) -> Option<ModIdentity> {
    addresses.iter().find_map(|address| identify_address(*address))
}

pub fn inventory_text() -> String {
    let Ok(registry) = mods().try_lock() else {
        return "<mod-registry-lock-unavailable>".to_string();
    };
    format_inventory(&registry.entries)
}

fn format_inventory(entries: &[ModIdentity]) -> String {
    if entries.is_empty() {
        return "<none>".to_string();
    }
    let mut text = String::with_capacity(entries.len().saturating_mul(160).min(256 * 1024));
    for (index, identity) in entries.iter().enumerate() {
        if index != 0 {
            text.push_str("\r\n");
        }
        let _ = write!(
            text,
            "name={} id={} version={} kind={} state={} handle={} path={}",
            identity.name,
            identity.id,
            identity.version.as_deref().unwrap_or("unknown"),
            identity.kind,
            identity.state,
            identity.module_handle.as_deref().unwrap_or("none"),
            identity.dll_path,
        );
    }
    text
}

pub fn recent_events_text(limit: usize) -> String {
    let Ok(events) = events().try_lock() else {
        return "<mod-event-lock-unavailable>".to_string();
    };
    format_recent_events(&events, limit)
}

fn format_recent_events(events: &VecDeque<LifecycleEvent>, limit: usize) -> String {
    if events.is_empty() {
        return "<none>".to_string();
    }
    let mut text = String::with_capacity(events.len().min(limit).saturating_mul(160).min(256 * 1024));
    for (index, event) in events.iter().skip(events.len().saturating_sub(limit)).enumerate() {
        if index != 0 {
            text.push_str("\r\n");
        }
        let _ = write!(
            text,
            "#{} {} thread={} mod={} ({}) phase={} detail={}",
            event.sequence,
            event.timestamp,
            event.thread_id,
            event.mod_name,
            event.mod_id,
            event.phase,
            event.detail,
        );
    }
    text
}

fn push_lifecycle_event(queue: &mut VecDeque<LifecycleEvent>, event: LifecycleEvent) {
    // Drop the oldest entry before push so a full 256-entry ring never
    // needs a transient 257th slot (which would double its backing buffer).
    while queue.len() >= 256 {
        queue.pop_front();
    }
    queue.push_back(event);
}

pub fn record_lifecycle(identity: &ModIdentity, phase: &str, detail: &str) {
    let event = LifecycleEvent {
        sequence: NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        timestamp: Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        thread_id: unsafe { GetCurrentThreadId() },
        mod_id: identity.id.clone(),
        mod_name: identity.name.clone(),
        phase: phase.to_string(),
        detail: detail.to_string(),
    };
    let sequence = event.sequence;
    let mut queue = events().lock().unwrap_or_else(|error| error.into_inner());
    push_lifecycle_event(&mut queue, event);
    drop(queue);

    let scope = format!("mod:{}", identity.name);
    let diagnostic = format!(
        "lifecycle#{sequence} | id={} | version={} | kind={} | phase={} | state={} | {}",
        identity.id,
        identity.version.as_deref().unwrap_or("unknown"),
        identity.kind,
        phase,
        identity.state,
        detail,
    );

    match phase {
        "scope_enter" | "scope_exit" => logging::scoped_trace_message(&scope, &diagnostic),
        _ => logging::scoped_debug_message(&scope, &diagnostic),
    }

    match phase {
        "load_success" => logging::scoped_info_message(
            &scope,
            &format!(
                "Loaded {} ({})",
                identity.version.as_deref().unwrap_or("unknown version"),
                identity.kind,
            ),
        ),
        "load_failed" => logging::scoped_error_message(&scope, &format!("Load failed: {detail}")),
        "crash" => logging::scoped_error_message(&scope, &format!("Crashed: {detail}")),
        "stdio_capture_failed" => {
            logging::scoped_warn_message(&scope, &format!("Output capture unavailable: {detail}"))
        }
        _ => {}
    }
}

/// Runtime diagnostics are intentionally memory-only. Crash reports query the
/// registry and recent-event ring directly; no standalone mod-registry.json is
/// written into the user's log directory.
pub fn write_registry_snapshot() -> std::io::Result<()> {
    Ok(())
}

fn bracket_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    let end = rest.find(']')?;
    let value = rest[..end].trim();
    (!value.is_empty()).then_some(value)
}

fn token_prefix(line: &str) -> Option<&str> {
    let end = line.find([':', '|'])?;
    let value = line[..end].trim();
    (!value.is_empty() && value.len() <= 64).then_some(value)
}

fn canonical_text(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn path_key(path: &str) -> String {
    let mut path = path.replace('/', "\\");
    path.make_ascii_lowercase();
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(name: &str, aliases: &[&str]) -> ModIdentity {
        ModIdentity {
            id: name.into(),
            name: name.into(),
            version: None,
            kind: "test".into(),
            dll_path: format!(r"D:\Mod\{name}.dll"),
            aliases: aliases.iter().map(|a| (*a).into()).collect(),
            module_handle: None,
            state: "loaded".into(),
        }
    }

    #[test]
    fn large_alias_sets_preserve_first_spelling_and_order() {
        let path = Path::new(r"D:\Mods\Alpha.dll");
        for count in [0, 4, 32, 64, 96, 128, 512, 2048] {
            let extras: Vec<_> = (0..count).map(|i| match i % 7 {
                0 => " ALPHA ".to_string(),
                1 => " 地图 ".to_string(),
                2 => format!(" alias{} ", i / 2),
                _ => format!("Alias{i}"),
            }).collect();
            let mut reference = Vec::<String>::new();
            for value in ["Alpha", " alpha ", "Alpha"].into_iter().chain(extras.iter().map(String::as_str)) {
                let normalized = value.trim();
                if !normalized.is_empty()
                    && !reference.iter().any(|old| old.eq_ignore_ascii_case(normalized))
                {
                    reference.push(normalized.to_string());
                }
            }
            assert_eq!(default_aliases("Alpha", " alpha ", path, &extras), reference);
        }
        let repeated = vec![" ALPHA ".to_string(); 2048];
        assert_eq!(default_aliases("Alpha", "alpha", path, &repeated), ["Alpha"]);
    }

    fn fixture_event(sequence: u64) -> LifecycleEvent {
        LifecycleEvent {
            sequence,
            timestamp: "2027-01-01 00:00:01.234".into(),
            thread_id: 7,
            mod_id: format!("id-{sequence}"),
            mod_name: "测试 Mod".into(),
            phase: "load_begin".into(),
            detail: "detail with \r\n line break".into(),
        }
    }

    #[test]
    fn crash_diagnostic_text_keeps_original_fields_and_separators() {
        let entries = [entry("测试", &["abc"]), entry("M2", &["alias"])];
        let expected = entries.iter().map(|m| format!(
            "name={} id={} version={} kind={} state={} handle={} path={}",
            m.name, m.id, m.version.as_deref().unwrap_or("unknown"), m.kind, m.state,
            m.module_handle.as_deref().unwrap_or("none"), m.dll_path,
        )).collect::<Vec<_>>().join("\r\n");
        assert_eq!(format_inventory(&entries), expected);
        assert_eq!(format_inventory(&[]), "<none>");
        let events: VecDeque<_> = (1..=4).map(fixture_event).collect();
        for limit in [0, 1, 3, 4, 99] {
            let expected = events.iter().rev().take(limit).rev().map(|e| format!(
                "#{} {} thread={} mod={} ({}) phase={} detail={}",
                e.sequence, e.timestamp, e.thread_id, e.mod_name, e.mod_id, e.phase, e.detail,
            )).collect::<Vec<_>>().join("\r\n");
            assert_eq!(format_recent_events(&events, limit), expected);
        }
        assert_eq!(format_recent_events(&VecDeque::new(), 0), "<none>");
        let scopes = [
            ActiveScope { token: 1, identity: entries[0].clone(), phase: "加载".into(), thread_id: 7 },
            ActiveScope { token: 2, identity: entries[1].clone(), phase: "start".into(), thread_id: 9 },
        ];
        assert_eq!(format_active_context(&[]), "<none>");
        assert_eq!(format_active_context(&scopes), "测试 (测试) phase=加载 thread=7 | M2 (M2) phase=start thread=9");
    }

    #[test]
    fn recent_lifecycle_ring_retains_last_256_without_extra_capacity() {
        let mut events = VecDeque::new();
        for i in 0..1024 {
            push_lifecycle_event(&mut events, fixture_event(i));
        }
        assert_eq!(events.len(), 256);
        assert_eq!(events.front().unwrap().sequence, 768);
        assert_eq!(events.back().unwrap().sequence, 1023);
        assert!(events.capacity() <= 256);
    }

    #[test]
    fn exact_priority_and_overlapping_aliases_preserve_ownership() {
        let entries = [
            entry("M1", &["core", "core-kit", "abc", "地图"]),
            entry("M2", &["Core", "kitpack", "distinct"]),
        ];
        let index = Owners::build(&entries);
        for (line, expected) in [
            ("[Core] prefix chooses first", Some(0)),
            ("DISTINCT: other", Some(1)),
            ("event caught in Core-Kit", None),
            ("event contains kitpack and DISTINCT", Some(1)),
            ("event contains kitpack and 地图", None),
            ("event contains 地图", Some(0)),
            ("event mentions abc only", None),
            ("missing alias", None),
        ] {
            assert_eq!(index.resolve(&entries, line), expected, "{line}");
        }
    }

    #[test]
    fn changing_registry_rebuilds_alias_search_without_reassigning_path_order() {
        let mut registry = Registry::default();
        let old = entry("M1", &["firstalias"]);
        registry.push(path_key(&old.dll_path), old);
        assert!(registry.resolve_output("contains firstalias").is_some());
        let duplicate = entry("M2", &["firstalias"]);
        registry.push(path_key(&duplicate.dll_path), duplicate);
        assert!(registry.resolve_output("contains firstalias").is_none());
        assert_eq!(
            registry
                .resolve_output("[firstalias] exact prefix")
                .unwrap()
                .id,
            "M1"
        );
        assert_eq!(registry.by_path[&path_key(r"d:/mod/M2.dll")], 1);
    }
}
