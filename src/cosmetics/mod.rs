// SPDX-License-Identifier: GPL-3.0-only
//! BLoader 内置披风模块（Cosmetics 移植）。
//!
//! 来源：https://github.com/Chlna6666/Cosmetics（同作者、GPL-3.0-only）。
//! 本模块只提供披风/本地 Persona 资源与 JSON 覆盖规则；所有 WinHTTP 钩子、
//! 请求表、响应捕获与回放都由 [`crate::network`] 统一承载。模块以
//! [`crate::network::Feature`] 形式注册，不自行安装任何网络钩子。
//!
//! 与独立 DLL 的差异：
//! - 规则完全由外部 `cosmetics.json`（缺失时使用内置默认规则）驱动；
//! - 披风包除原 ZIP 外支持解包文件夹，并可扫描游戏 com.mojang 的
//!   `capes/` 目录（GDK/UWP/预览/重定向感知，见 `cape_roots`）；
//! - 高像素披风纹理固定规范到 64x32，避免玩家披风不显示、鞘翅正常。
pub mod cape_roots;
pub mod cape_sections;
mod cape_thumbnail;
mod community_capes;
pub mod local_capes;
pub mod overlay;
pub mod persona;
pub mod persona_pack;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::Config;
use crate::network::{self, Feature, Rule};
use crate::platform::logging;

static ENABLED: AtomicBool = AtomicBool::new(false);
static CREATED: AtomicBool = AtomicBool::new(false);

/// Built-in HTTP rules for the cape module. The shared network engine merges
/// these with other built-in loader features (for example Persona repair).
const DEFAULT_RULES_JSON: &str = r#"{
  "enabled": true,
  "max_capture_bytes": 4194304,
  "debug": {"verbose": true, "response_shape": false},
  "rules": [
    {
      "name": "dressing_room_capes",
      "host": "store.mktpl.minecraft-services.net",
      "path": "/api/v2.0/layout/pages/DressingRoom_Capes",
      "method": "GET,POST",
      "mode": "append_array",
      "file": "overrides/capes_items.json",
      "local_only": true
    },
    {
      "name": "local_persona_profile",
      "host": "store.mktpl.minecraft-services.net",
      "path": "/api/v2.0/layout/pages/DressingRoom_PersonaProfile",
      "method": "GET,POST",
      "mode": "persona_profile",
      "file": "overrides/persona_profile_items.json",
      "local_only": true
    },
    {
      "name": "catalog_custom_item_metadata",
      "host": "20ca2.playfabapi.com",
      "path": "/Catalog/GetPublishedItem",
      "method": "POST",
      "mode": "catalog_item",
      "catalog_directory": "overrides/catalog",
      "local_only": true
    }
  ]
}"#;

fn default_rules() -> network::Config {
    serde_json::from_str(DEFAULT_RULES_JSON).expect("built-in cosmetics rules JSON is valid")
}

struct CosmeticsFeature {
    locale: String,
    cape_roots: Vec<PathBuf>,
    community_enabled: bool,
    thumbnailer: Option<Arc<cape_thumbnail::CapeThumbnailer>>,
}

impl Feature for CosmeticsFeature {
    fn scope(&self) -> &'static str {
        "cosmetics"
    }
    fn enabled(&self) -> bool {
        ENABLED.load(Ordering::Acquire)
    }
    fn rules(&self) -> Vec<Rule> {
        default_rules().rules
    }
    fn virtual_host(&self) -> Option<&'static str> {
        Some(persona::LOCAL_HOST)
    }
    fn asset(&self, path: &str) -> Option<(Vec<u8>, bool)> {
        if let Some((bytes, kind)) = local_capes::asset(path) {
            return Some((bytes.to_vec(), kind == local_capes::AssetType::Png));
        }
        community_capes::asset(path)
            .map(|(bytes, kind)| (bytes, kind == local_capes::AssetType::Png))
    }
    fn catalog_lookup(&self, item_id: &str) -> Option<Vec<u8>> {
        local_capes::catalog(item_id)
            .map(ToOwned::to_owned)
            .or_else(|| community_capes::catalog(item_id))
    }
    fn rewrite_rule(
        &self,
        base: &Path,
        rule: &Rule,
        request: &[u8],
        body: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        overlay::overlay(base, rule, request, body)
    }
    fn prepare(&self) {
        let registry = local_capes::initialize(
            &self.cape_roots,
            &self.locale,
            self.thumbnailer.as_deref(),
        );
        let logger = |message: &str| logging::scoped_debug_message("cosmetics", message);
        let info_log = |message: &str| logging::scoped_info_message("cosmetics", message);
        let warn_log = |message: &str| logging::scoped_warn_message("cosmetics", message);
        logger("============================================================");
        logger(&format!(
            "BLoader {} built-in cosmetics | origin=Chlna6666/Cosmetics | license=GPL-3.0-only",
            crate::platform::build_info::VERSION
        ));
        logger("Source: https://github.com/Chlna6666/Cosmetics");
        logger(
            "Scope: local cape catalog, virtual thumbnails and Persona download; no Minecraft skin/equip hook",
        );
        logger("logs=bloader latest.log scope=cosmetics persona_atlas=64x32");
        logger(&format!(
            "local_capes ZIP_SCAN complete discovered={} validated={} rejected={} skipped={} roots={} registered_items={} registered_assets={} native_persona={} generated_persona={} in_game_loaded=UNVERIFIED",
            registry.discovered_packs,
            registry.accepted,
            registry.rejected,
            registry
                .discovered_packs
                .saturating_sub(registry.accepted + registry.rejected),
            registry.discovered_roots,
            local_capes::count(),
            registry.asset_count(),
            registry.native_payloads,
            registry.generated_persona_payloads
        ));
        for diagnostic in &registry.diagnostics {
            if let Some(reason) = diagnostic.strip_prefix("CAPE_REJECTED ") {
                warn_log(&format!("cape pack rejected: {reason}"));
            } else {
                logger(&format!("local_capes: {diagnostic}"));
            }
        }
        logger(&format!(
            "cape thumbnail renderer={}",
            if self.thumbnailer.is_some() {
                "vanilla_dummy"
            } else {
                "neutral_fallback"
            }
        ));
        info_log(&format!(
            "cape scan discovered={} loaded={} failed={} items={} candidate_roots={} existing_cape_roots={}",
            registry.discovered_packs,
            registry.accepted,
            registry.rejected,
            local_capes::count(),
            self.cape_roots.len(),
            registry.discovered_roots
        ));
        if registry.discovered_packs == 0 {
            info_log(
                "no local cape packs found in the instance's com.mojang/capes roots; the wardrobe cannot display imported capes until resources are discovered",
            );
        }
        for item in local_capes::items() {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            let name = item.get("title").and_then(|v| v.as_str()).unwrap_or("?");
            let author = item
                .get("creatorName")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let pack_id = item
                .pointer("/packIdentity/0/uuid")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let pack_version = item
                .pointer("/packIdentity/0/version")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            logger(&format!(
                "local_capes ITEM_REGISTERED name={name} author={author} item_uuid={id} pack_uuid={pack_id} pack_version={pack_version} game_loaded=UNVERIFIED"
            ));
        }
        logger("official_cape_preview: client-only UI projection, not authenticated entitlements");
        logger(
            "No third-party catalog or entitlement service is contacted; original account receipts remain untouched",
        );
        // Synchronously pre-register cached community capes before the first
        // game wardrobe request. Disk I/O only; never waits for the CDN.
        community_capes::preload(
            crate::platform::utils::get_loader_directory()
                .join("cache")
                .join("community-capes"),
            self.locale.clone(),
            self.community_enabled,
            self.thumbnailer.clone(),
        );
    }
    fn local_item_count(&self) -> usize {
        local_capes::count()
    }
}

/// Builds the cosmetics feature for the shared network engine. Bootstrap
/// passes the returned feature to [`crate::network::install`].
pub fn feature(config: &Config, game_dir: &Path) -> Arc<dyn Feature> {
    CREATED.store(true, Ordering::SeqCst);
    ENABLED.store(config.enable_cosmetics, Ordering::SeqCst);
    let roots = cape_roots::resolve_roots(config, game_dir);
    let thumbnailer = cape_thumbnail::load_for_game(config, game_dir).map(Arc::new);
    Arc::new(CosmeticsFeature {
        locale: config.default_locale.clone(),
        cape_roots: roots,
        community_enabled: config.enable_community_capes,
        thumbnailer,
    })
}

/// Bootstrap calls this after the critical startup interval. Already
/// downloaded offers are still available synchronously through prepare().
pub fn refresh_community_after_startup() {
    if CREATED.load(Ordering::Acquire) && ENABLED.load(Ordering::Acquire) {
        community_capes::refresh();
    }
}

/// config.json 热重载扇出点（Config::apply_update 调用）。
pub fn update_config(config: &Config) {
    ENABLED.store(config.enable_cosmetics, Ordering::SeqCst);
    community_capes::set_enabled(config.enable_cosmetics && config.enable_community_capes);
}

/// 独立 Cosmetics.dll 抑制判断：内置启用时跳过同名原生 mod 包，
/// 避免两套 WinHTTP 钩子叠加。内置模块不会复用第三方 Mod 数据目录。
pub fn should_suppress_native_mod(package_name: &str) -> bool {
    // DllMain 预加载阶段每个包都会查询一次；结果缓存（重启生效）。
    static BUILTIN_ENABLED_EARLY: OnceLock<bool> = OnceLock::new();
    let enabled = *BUILTIN_ENABLED_EARLY.get_or_init(builtin_enabled_early);
    enabled && matches_suppressed_name(package_name)
}

/// 早期（DllMain 预加载阶段，先于 Config::load）判断内置披风是否启用。
fn builtin_enabled_early() -> bool {
    let default = crate::config::Config::default().enable_cosmetics;
    let path = crate::config::config_file_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return default;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return default;
    };
    value
        .get("enable_cosmetics")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default)
}

fn matches_suppressed_name(package_name: &str) -> bool {
    package_name.eq_ignore_ascii_case("Cosmetics")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_local_cape_navigation_is_enabled() {
        let rules = default_rules();
        let profile = rules
            .rules
            .iter()
            .find(|rule| rule.path == "/api/v2.0/layout/pages/DressingRoom_PersonaProfile")
            .expect("PersonaProfile local navigation rule");
        assert!(profile.local_only);
        assert!(profile.enabled);
        assert!(matches!(profile.mode, network::Mode::PersonaProfile));
    }

    #[test]
    fn builtin_cosmetics_rules_are_local_only_without_cosmos_entries() {
        let rules = default_rules();
        assert!(rules.enabled);
        assert_eq!(rules.rules.len(), 3);
        for rule in &rules.rules {
            assert!(rule.local_only, "{} must be local_only", rule.name);
        }
    }

    #[test]
    fn suppression_matches_only_the_cosmetics_package_name() {
        assert!(matches_suppressed_name("Cosmetics"));
        assert!(matches_suppressed_name("cosmetics"));
        assert!(!matches_suppressed_name("JadeLike"));
        assert!(!matches_suppressed_name(""));
    }
}
