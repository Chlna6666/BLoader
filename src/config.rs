use serde::{Deserialize, Serialize};
use std::fs;
use std::sync::OnceLock;
use notify::{Config as NotifyConfig, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::RwLock;

use crate::platform::{file_io_policy, logging};
use crate::platform::utils::get_exe_directory;

const DEFAULT_REDIRECTION_ROOT: &str = "Minecraft Bedrock";
const DEFAULT_LOG_ARCHIVE_DAYS: u32 = 7;
const REMOVED_CONFIG_KEYS: &[&str] = &[
    "xgameruntime_redirection",
    "editor_mode",
    "lock_mouse_on_launch",
    "unlock_mouse_hotkey",
    "reduce_pixels",
    // Built-in Cosmetics uses fixed internal behavior and never accepts
    // a legacy standalone Mod directory or experimental texture mode.
    "cosmetics_dir",
    "cosmetics_cape_texture",
];

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileRedirectionConfig {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Config {
    #[serde(default = "default_false")]
    pub enable_debug_console: bool,

    #[serde(default = "default_false")]
    pub enable_redirection: bool,

    #[serde(default = "default_redirection_root")]
    pub redirection_root: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vanilla_skin_pack_redirect: Option<String>,

    #[serde(default)]
    pub file_redirections: Vec<FileRedirectionConfig>,

    #[serde(default)]
    pub mods: Vec<String>,

    #[serde(default = "default_false")]
    pub disable_mod_loading: bool,

    #[serde(default = "default_false")]
    pub enable_network_hooks: bool,

    #[serde(default = "default_false")]
    pub enable_p2p_redirection: bool,

    #[serde(default)]
    pub p2p_target_ip: String,

    #[serde(default = "default_network_listen_port")]
    pub network_listen_port: u16,

    #[serde(default = "default_true")]
    pub enable_mc_bug_fix: bool,

    /// Local, read-only startup report. Older config files remain untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_resource_packs: Option<bool>,

    #[serde(default = "default_net_hex_bytes")]
    pub network_log_hex_bytes: usize,

    #[serde(default = "default_false")]
    pub network_verbose: bool,

    #[serde(default = "default_ignore_ports")]
    pub network_ignore_ports: Vec<u16>,

    #[serde(default = "default_true")]
    pub enable_cosmetics: bool,

    /// Independently toggle the remote community cape catalog.
    #[serde(default = "default_true")]
    pub enable_community_capes: bool,

    /// Native crash capture (external debugger, first-chance witness and
    /// in-process crash reports). Enabled by default; disable to turn the
    /// capture subsystem off entirely.
    #[serde(default = "default_true")]
    pub enable_crash_capture: bool,

    #[serde(default = "default_log_level")]
    pub log_level: String,

    #[serde(default = "default_log_archive_days")]
    pub log_archive_days: u32,

    #[serde(default = "default_locale")]
    pub default_locale: String,

    /// Replace the Xbox/WGS XGameSave provider with BLoader's folder-backed
    /// custom cloud-save implementation. Restart the game after changing.
    #[serde(default = "default_false")]
    pub enable_custom_cloud_saves: bool,

    /// Root directory for custom cloud saves. Relative paths resolve against
    /// the BLoader module directory.
    #[serde(default = "default_custom_cloud_saves_root")]
    pub custom_cloud_saves_root: String,

    #[serde(default = "default_custom_cloud_saves_quota_mb")]
    pub custom_cloud_saves_quota_mb: u64,

    /// When both endpoint and bucket are non-empty, custom cloud saves use this
    /// S3-compatible object store instead of `custom_cloud_saves_root`.
    #[serde(default)]
    pub custom_cloud_saves_s3_endpoint: String,

    #[serde(default)]
    pub custom_cloud_saves_s3_bucket: String,

    #[serde(default = "default_custom_cloud_saves_s3_region")]
    pub custom_cloud_saves_s3_region: String,

    #[serde(default = "default_custom_cloud_saves_s3_prefix")]
    pub custom_cloud_saves_s3_prefix: String,

    #[serde(default = "default_true")]
    pub custom_cloud_saves_s3_path_style: bool,

    /// When non-empty, custom cloud saves use this WebDAV collection directly
    /// (no local cache). Takes precedence over S3/folder when set.
    #[serde(default)]
    pub custom_cloud_saves_webdav_endpoint: String,

    #[serde(default)]
    pub custom_cloud_saves_credential: String,

    #[serde(default = "default_custom_cloud_saves_webdav_prefix")]
    pub custom_cloud_saves_webdav_prefix: String,

    /// Isolate custom cloud saves per Xbox user (xuid) by default.
    #[serde(default = "default_true")]
    pub custom_cloud_saves_isolate_users: bool,
}

fn default_false() -> bool {
    false
}

fn default_true() -> bool {
    true
}

fn default_network_listen_port() -> u16 {
    19132
}

fn default_net_hex_bytes() -> usize {
    0
}

fn default_ignore_ports() -> Vec<u16> {
    vec![7897]
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_log_archive_days() -> u32 {
    DEFAULT_LOG_ARCHIVE_DAYS
}

fn default_locale() -> String {
    "zh_CN".to_string()
}

fn default_redirection_root() -> String {
    DEFAULT_REDIRECTION_ROOT.to_string()
}

fn default_custom_cloud_saves_root() -> String {
    "CloudSaves".to_string()
}

fn default_custom_cloud_saves_quota_mb() -> u64 {
    0
}

fn default_custom_cloud_saves_s3_region() -> String {
    "us-east-1".to_string()
}

fn default_custom_cloud_saves_s3_prefix() -> String {
    "bloader".to_string()
}

fn default_custom_cloud_saves_webdav_prefix() -> String {
    "bloader".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enable_debug_console: false,
            enable_redirection: false,
            redirection_root: default_redirection_root(),
            vanilla_skin_pack_redirect: None,
            file_redirections: Vec::new(),
            mods: Vec::new(),
            disable_mod_loading: false,
            enable_network_hooks: false,
            enable_p2p_redirection: false,
            p2p_target_ip: String::new(),
            network_listen_port: default_network_listen_port(),
            enable_mc_bug_fix: true,
            audit_resource_packs: None,
            network_log_hex_bytes: 0,
            network_verbose: false,
            network_ignore_ports: default_ignore_ports(),
            enable_cosmetics: true,
            enable_community_capes: true,
            enable_crash_capture: true,
            log_level: default_log_level(),
            log_archive_days: default_log_archive_days(),
            default_locale: default_locale(),
            enable_custom_cloud_saves: false,
            custom_cloud_saves_root: default_custom_cloud_saves_root(),
            custom_cloud_saves_quota_mb: default_custom_cloud_saves_quota_mb(),
            custom_cloud_saves_s3_endpoint: String::new(),
            custom_cloud_saves_s3_bucket: String::new(),
            custom_cloud_saves_s3_region: default_custom_cloud_saves_s3_region(),
            custom_cloud_saves_s3_prefix: default_custom_cloud_saves_s3_prefix(),
            custom_cloud_saves_s3_path_style: true,
            custom_cloud_saves_webdav_endpoint: String::new(),
            custom_cloud_saves_credential: String::new(),
            custom_cloud_saves_webdav_prefix: default_custom_cloud_saves_webdav_prefix(),
            custom_cloud_saves_isolate_users: true,
        }
    }
}

static CONFIG_WATCHER: OnceLock<RwLock<Option<RecommendedWatcher>>> = OnceLock::new();

pub fn ensure_config_watcher() {
    let watcher_slot = CONFIG_WATCHER.get_or_init(|| RwLock::new(None));
    if watcher_slot.read().is_some() {
        return;
    }

    let cfg_path = config_path();
    let parent_dir = match cfg_path.parent() {
        Some(p) => p.to_path_buf(),
        None => return,
    };

    let target_file = cfg_path.clone();
    let watcher = RecommendedWatcher::new(
        move |result: Result<notify::Event, notify::Error>| {
            let Ok(event) = result else { return };
            if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                return;
            }
            if !event.paths.iter().any(|p| p == &target_file) {
                return;
            }

            let new_config = Config::load();
            Config::apply_update(&new_config);
        },
        NotifyConfig::default(),
    );

    if let Ok(mut w) = watcher {
        if w.watch(&parent_dir, RecursiveMode::NonRecursive).is_ok() {
            *watcher_slot.write() = Some(w);
            logging::info_message(&format!(
                "[config] Hot-reload file watcher active for {}",
                cfg_path.display()
            ));
        }
    }
}

// Schema completeness depends only on top-level keys, not on serializing
// every already-decoded path, mod, credential and nested redirection again.
// The test below ties this list to Config's serialized default schema.
const REQUIRED_CONFIG_KEYS: &[&str] = &[
    "enable_debug_console", "enable_redirection", "redirection_root",
    "file_redirections", "mods", "disable_mod_loading", "enable_network_hooks",
    "enable_p2p_redirection", "p2p_target_ip", "network_listen_port",
    "enable_mc_bug_fix", "network_log_hex_bytes", "network_verbose",
    "network_ignore_ports", "enable_cosmetics", "enable_community_capes",
    "enable_crash_capture", "log_level", "log_archive_days", "default_locale",
    "enable_custom_cloud_saves", "custom_cloud_saves_root",
    "custom_cloud_saves_quota_mb", "custom_cloud_saves_s3_endpoint",
    "custom_cloud_saves_s3_bucket", "custom_cloud_saves_s3_region",
    "custom_cloud_saves_s3_prefix", "custom_cloud_saves_s3_path_style",
    "custom_cloud_saves_webdav_endpoint", "custom_cloud_saves_credential",
    "custom_cloud_saves_webdav_prefix", "custom_cloud_saves_isolate_users",
];

fn is_config_file_outdated(content: &str, loaded_cfg: &Config) -> bool {
    let Ok(serde_json::Value::Object(disk_obj)) = serde_json::from_str(content) else {
        return true;
    };
    // Keep the original JSON parser and object admission semantics. Only
    // the redundant typed serialization and value allocations are removed.
    REMOVED_CONFIG_KEYS.iter().any(|key| disk_obj.contains_key(*key))
        || REQUIRED_CONFIG_KEYS.iter().any(|key| !disk_obj.contains_key(*key))
        || (loaded_cfg.vanilla_skin_pack_redirect.is_some()
            && !disk_obj.contains_key("vanilla_skin_pack_redirect"))
        || (loaded_cfg.audit_resource_packs.is_some()
            && !disk_obj.contains_key("audit_resource_packs"))
}

fn merged_config_json(content: Option<&str>, config: &Config) -> std::io::Result<String> {
    let mut output = match content.and_then(|content| serde_json::from_str(content).ok()) {
        Some(serde_json::Value::Object(fields)) => fields,
        _ => serde_json::Map::new(),
    };
    let serde_json::Value::Object(typed) = serde_json::to_value(config)
        .map_err(|error| std::io::Error::other(error.to_string()))?
    else {
        return Err(std::io::Error::other("serialized config is not a JSON object"));
    };
    for key in REMOVED_CONFIG_KEYS {
        output.remove(*key);
    }
    // Move both maps from their existing Values instead of deep-cloning
    // launcher-owned fields and newly serialized BLoader-owned fields.
    output.extend(typed);
    serde_json::to_string_pretty(&output)
        .map_err(|error| std::io::Error::other(error.to_string()))
}

impl Config {
    pub fn load() -> Self {
        let config_path = config_path();
        logging::info_message(&format!("[config] Loading configuration file from: {}", config_path.display()));

        if !config_path.exists() {
            let default_config = Config::default();
            if file_io_policy::writes_allowed() {
                let _ = default_config.save();
            } else {
                logging::info_message(
                    "[config] Legacy UWP read-only mode: config.json is absent; using in-memory defaults without creating a file.",
                );
            }
            return default_config;
        }

        if let Ok(content) = fs::read_to_string(&config_path) {
            if let Ok(cfg) = serde_json::from_str::<Config>(&content) {
                if is_config_file_outdated(&content, &cfg) {
                    if file_io_policy::writes_allowed() {
                        logging::info_message(&format!("[config] Discovered outdated config.json schema; synchronizing BLoader-owned fields without deleting launcher-owned fields at {}", config_path.display()));
                        let _ = cfg.save();
                    } else {
                        logging::info_message(
                            "[config] Legacy UWP read-only mode: outdated config.json is accepted without rewriting it.",
                        );
                    }
                }
                return cfg;
            } else {
                logging::warn_message(&format!("[config] Failed to parse existing config.json format at {}", config_path.display()));
            }
        }

        let default_config = Config::default();
        if file_io_policy::writes_allowed() {
            let _ = default_config.save();
        } else {
            logging::warn_message(
                "[config] Legacy UWP read-only mode: invalid config.json was not replaced; using in-memory defaults.",
            );
        }
        default_config
    }

    pub fn apply_update(config: &Config) {
        logging::set_archive_retention_days(config.log_archive_days);
        crate::game::network_hook::update_config(config);
        crate::cosmetics::update_config(config);
        crate::bootstrap::cloud_saves::update_config(config);
        logging::info_message(&format!(
            "Config applied (locale={}, mods={}, redirection={}, network={}, listen={}, archive_days={})",
            config.default_locale,
            config.mods.len(),
            config.enable_redirection,
            config.enable_network_hooks,
            config.network_listen_port,
            config.log_archive_days
        ));
    }

    pub fn save(&self) -> std::io::Result<()> {
        if !file_io_policy::writes_allowed() {
            Self::apply_update(self);
            logging::warn_message(
                "[config] Legacy UWP read-only mode: config save skipped; changes apply only to the current process.",
            );
            return Ok(());
        }

        let path = config_path();
        let existing = fs::read_to_string(&path).ok();
        let json = merged_config_json(existing.as_deref(), self)?;
        let res = fs::write(path, json);
        if res.is_ok() {
            Self::apply_update(self);
        }
        res
    }

    pub fn reset_to_defaults(&mut self) {
        *self = Self::default();
        let _ = self.save();
    }
}

fn config_path() -> std::path::PathBuf {
    let loader_dir = crate::platform::utils::get_loader_directory();
    let loader_cfg = loader_dir.join("config.json");
    if loader_cfg.exists() {
        return loader_cfg;
    }

    let exe_dir = get_exe_directory();
    let exe_cfg = exe_dir.join("config.json");
    if exe_cfg.exists() {
        return exe_cfg;
    }

    loader_cfg
}

/// config.json 的实际解析路径（供无副作用早期读取，如内置披风的
/// DllMain 预加载阶段抑制判断）。
pub fn config_file_path() -> std::path::PathBuf {
    config_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_config_schema_matches_serialized_fields_and_optional_keys() {
        let default = Config::default();
        let value = serde_json::to_value(&default).unwrap();
        let fields = value.as_object().unwrap();
        let expected = REQUIRED_CONFIG_KEYS.iter().copied().collect::<std::collections::BTreeSet<_>>();
        let actual = fields.keys().map(String::as_str).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(expected, actual);
        assert!(!is_config_file_outdated(&value.to_string(), &default));

        for key in REQUIRED_CONFIG_KEYS {
            let mut partial = value.clone();
            partial.as_object_mut().unwrap().remove(*key);
            assert!(is_config_file_outdated(&partial.to_string(), &default), "missing {key}");
        }
        let mut optional = default;
        optional.audit_resource_packs = Some(false);
        optional.vanilla_skin_pack_redirect = Some("skin_packs/custom".into());
        assert!(is_config_file_outdated(&value.to_string(), &optional));
        let serialized = serde_json::to_value(&optional).unwrap();
        assert!(!is_config_file_outdated(&serialized.to_string(), &optional));
        for key in ["audit_resource_packs", "vanilla_skin_pack_redirect"] {
            let mut partial = serialized.clone();
            partial.as_object_mut().unwrap().remove(key);
            assert!(is_config_file_outdated(&partial.to_string(), &optional));
        }
    }
    #[test]
    fn config_accepts_launcher_runtime_fields_only() {
        let config: Config = serde_json::from_str(
            r#"{
                "disable_mod_loading": true,
                "enable_redirection": true,
                "redirection_root": "C:\\Games\\Minecraft\\Minecraft Bedrock",
                "vanilla_skin_pack_redirect": "C:\\BMCBL\\skin_packs\\custom",
                "file_redirections": [
                    {
                        "source": "C:\\Games\\Minecraft\\data\\skin_packs\\vanilla",
                        "target": "C:\\BMCBL\\skin_packs\\custom",
                        "kind": "directory"
                    }
                ],
                "mods": ["mods/example.dll"]
            }"#,
        )
        .unwrap();

        assert!(config.disable_mod_loading);
        assert!(config.enable_redirection);
        assert_eq!(
            config.vanilla_skin_pack_redirect.as_deref(),
            Some(r"C:\BMCBL\skin_packs\custom")
        );
        assert_eq!(config.log_archive_days, DEFAULT_LOG_ARCHIVE_DAYS);
        assert!(!config.enable_custom_cloud_saves);
        assert_eq!(config.custom_cloud_saves_root, "CloudSaves");
        assert_eq!(config.custom_cloud_saves_quota_mb, 0);
        assert!(config.custom_cloud_saves_s3_endpoint.is_empty());
        assert_eq!(config.custom_cloud_saves_s3_region, "us-east-1");
        assert_eq!(config.custom_cloud_saves_s3_prefix, "bloader");
        assert!(config.custom_cloud_saves_s3_path_style);
        assert!(config.custom_cloud_saves_webdav_endpoint.is_empty());
        assert_eq!(config.custom_cloud_saves_webdav_prefix, "bloader");
        assert_eq!(config.file_redirections.len(), 1);
        assert_eq!(config.mods, vec!["mods/example.dll"]);
    }

    #[test]
    fn config_defaults_to_relative_redirection_root() {
        let config = Config::default();
        assert_eq!(config.redirection_root, DEFAULT_REDIRECTION_ROOT);
        assert!(config.vanilla_skin_pack_redirect.is_none());
        assert_eq!(config.log_archive_days, DEFAULT_LOG_ARCHIVE_DAYS);

        let parsed: Config = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(parsed.redirection_root, DEFAULT_REDIRECTION_ROOT);
        assert!(parsed.vanilla_skin_pack_redirect.is_none());
        assert_eq!(parsed.log_archive_days, DEFAULT_LOG_ARCHIVE_DAYS);
        assert!(parsed.enable_community_capes);
        assert_eq!(parsed.audit_resource_packs, None);
        assert!(serde_json::to_value(parsed)
            .unwrap()
            .get("audit_resource_packs")
            .is_none());
        let audit: Config = serde_json::from_str(r#"{"audit_resource_packs":true}"#).unwrap();
        assert_eq!(audit.audit_resource_packs, Some(true));
    }

    #[test]
    fn config_accepts_user_custom_json() {
        let json = r#"{
          "enable_debug_console": true,
          "enable_redirection": false,
          "disable_mod_loading": false,
          "vanilla_skin_pack_redirect": null,
          "log_archive_days": 14,
          "file_redirections": [],
          "redirection_root": "Minecraft Bedrock",
          "mods": []
        }"#;

        let config: Config = serde_json::from_str(json).unwrap();
        assert!(config.enable_debug_console);
        assert!(!config.enable_redirection);
        assert!(!config.disable_mod_loading);
        assert!(config.vanilla_skin_pack_redirect.is_none());
        assert_eq!(config.log_archive_days, 14);
        assert_eq!(config.redirection_root, "Minecraft Bedrock");
    }

    #[test]
    fn config_detects_outdated_file_and_prepares_sync() {
        let old_json = r#"{
          "enable_debug_console": true,
          "enable_redirection": false
        }"#;

        let loaded: Config = serde_json::from_str(old_json).unwrap();
        assert!(is_config_file_outdated(old_json, &loaded));

        let complete_json = serde_json::to_string_pretty(&loaded).unwrap();
        assert!(!is_config_file_outdated(&complete_json, &loaded));
    }

    #[test]
    fn legacy_cosmetics_settings_do_not_survive_config_serialization() {
        let input = r#"{
            "enable_cosmetics": true,
            "cosmetics_dir": "mods/Cosmetics",
            "cosmetics_cape_texture": "original",
            "launcher_owned_value": "keep"
        }"#;
        let config: Config = serde_json::from_str(input).unwrap();
        assert!(config.enable_cosmetics);
        assert!(is_config_file_outdated(input, &config));
        let output = merged_config_json(Some(input), &config).unwrap();
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(value.get("cosmetics_dir").is_none());
        assert!(value.get("cosmetics_cape_texture").is_none());
        assert_eq!(value.get("launcher_owned_value"), Some(&serde_json::json!("keep")));
        assert_eq!(value.get("enable_cosmetics"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn config_sync_removes_dead_bloader_fields_and_preserves_launcher_fields() {
        let legacy_json = r#"{
          "editor_mode": false,
          "lock_mouse_on_launch": false,
          "unlock_mouse_hotkey": "ALT",
          "reduce_pixels": 20,
          "shortcut_silent_launch": true,
          "launcher_owned_value": "keep-me"
        }"#;
        let config: Config = serde_json::from_str(legacy_json).unwrap();
        assert!(is_config_file_outdated(legacy_json, &config));

        let merged = merged_config_json(Some(legacy_json), &config).unwrap();
        let value: serde_json::Value = serde_json::from_str(&merged).unwrap();
        let object = value.as_object().unwrap();

        for key in [
            "editor_mode",
            "lock_mouse_on_launch",
            "unlock_mouse_hotkey",
            "reduce_pixels",
        ] {
            assert!(!object.contains_key(key));
        }
        assert_eq!(object.get("shortcut_silent_launch"), Some(&serde_json::json!(true)));
        assert_eq!(
            object.get("launcher_owned_value"),
            Some(&serde_json::json!("keep-me"))
        );
        assert_eq!(
            object.get("log_archive_days"),
            Some(&serde_json::json!(DEFAULT_LOG_ARCHIVE_DAYS))
        );
    }
}
