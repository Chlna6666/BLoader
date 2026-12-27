// SPDX-License-Identifier: GPL-3.0-or-later
//
// Custom XGameSave cloud-save provider, enabled through config.json:
//   enable_custom_cloud_saves: true
//   custom_cloud_saves_root: "CloudSaves" (relative to BLoader directory)
//   custom_cloud_saves_quota_mb: 4096
//
// When enabled, QueryApiImpl returns a BLoader-owned IXGameSaveImpl3 COM
// object backed by the configured folder instead of the Xbox/WGS provider.
// The folder can live inside a synced directory (OneDrive, Syncthing, a
// network share, etc.) to provide custom cloud saves without Xbox storage.

mod abi;
mod provider;
mod s3;
mod store;
mod webdav;

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use parking_lot::RwLock;

pub(crate) use abi::CLSID_XGAMESAVE_IMPL;
pub(crate) use provider::query_interface;

const DEFAULT_CLOUD_SAVES_ROOT: &str = "CloudSaves";
const DEFAULT_QUOTA_MB: u64 = 4096;
const MAX_QUOTA_MB: u64 = 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct S3Settings {
    endpoint: String,
    bucket: String,
    region: String,
    prefix: String,
    access_key: String,
    secret_key: String,
    path_style: bool,
}

impl Drop for S3Settings {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.access_key.zeroize();
        self.secret_key.zeroize();
    }
}

impl S3Settings {
    fn is_configured(&self) -> bool {
        !self.endpoint.trim().is_empty() || !self.bucket.trim().is_empty()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WebDavSettings {
    endpoint: String,
    username: String,
    password: String,
    prefix: String,
}

impl Drop for WebDavSettings {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.username.zeroize();
        self.password.zeroize();
    }
}

impl WebDavSettings {
    fn is_configured(&self) -> bool {
        !self.endpoint.trim().is_empty()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CloudConfig {
    enabled: bool,
    root: PathBuf,
    quota_bytes: u64,
    s3: S3Settings,
    webdav: WebDavSettings,
    credential: String,
    isolate_users: bool,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            root: resolve_root(DEFAULT_CLOUD_SAVES_ROOT),
            quota_bytes: DEFAULT_QUOTA_MB * 1024 * 1024,
            s3: S3Settings {
                endpoint: String::new(),
                bucket: String::new(),
                region: "us-east-1".to_string(),
                prefix: String::new(),
                access_key: String::new(),
                secret_key: String::new(),
                path_style: true,
            },
            webdav: WebDavSettings {
                endpoint: String::new(),
                username: String::new(),
                password: String::new(),
                prefix: "bloader".to_string(),
            },
            credential: String::new(),
            isolate_users: true,
        }
    }
}

static CONFIG: OnceLock<RwLock<CloudConfig>> = OnceLock::new();

fn config_cell() -> &'static RwLock<CloudConfig> {
    CONFIG.get_or_init(|| RwLock::new(CloudConfig::default()))
}

fn resolve_root(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    let path = if trimmed.is_empty() {
        Path::new(DEFAULT_CLOUD_SAVES_ROOT)
    } else {
        Path::new(trimmed)
    };
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        crate::platform::utils::get_loader_directory().join(path)
    }
}

pub(crate) fn update_config(config: &crate::config::Config) {
    let root = resolve_root(&config.custom_cloud_saves_root);
    let quota_mb = config.custom_cloud_saves_quota_mb.min(MAX_QUOTA_MB);
    let quota_bytes = if quota_mb == 0 {
        0
    } else {
        quota_mb.saturating_mul(1024 * 1024)
    };
    let next = CloudConfig {
        enabled: config.enable_custom_cloud_saves,
        root,
        quota_bytes,
        s3: S3Settings {
            endpoint: config.custom_cloud_saves_s3_endpoint.trim().to_string(),
            bucket: config.custom_cloud_saves_s3_bucket.trim().to_string(),
            region: config.custom_cloud_saves_s3_region.trim().to_string(),
            prefix: config.custom_cloud_saves_s3_prefix.trim().trim_matches('/').to_string(),
            access_key: String::new(),
            secret_key: String::new(),
            path_style: config.custom_cloud_saves_s3_path_style,
        },
        webdav: WebDavSettings {
            endpoint: config.custom_cloud_saves_webdav_endpoint.trim().to_string(),
            username: String::new(),
            password: String::new(),
            prefix: config.custom_cloud_saves_webdav_prefix.trim().trim_matches('/').to_string(),
        },
        credential: config.custom_cloud_saves_credential.clone(),
        isolate_users: config.custom_cloud_saves_isolate_users,
    };
    let cell = config_cell();
    let changed = *cell.read() != next;
    if changed {
        let backend = if next.webdav.is_configured() { "WebDAV" }
            else if next.s3.is_configured() { "S3" } else { "folder" };
        log(&format!("config enabled={} backend={backend}", next.enabled));
    }
    *cell.write() = next;
}

pub(crate) fn enabled() -> bool {
    config_cell().read().enabled
}

fn snapshot() -> CloudConfig {
    config_cell().read().clone()
}

fn open_credentials(key: &[u8], sealed: &mut [u8], aad: &[u8]) -> Option<(String, String)> {
    use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).ok()?);
    let (nonce, data) = sealed.split_at_mut_checked(12)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let data = key.open_in_place(nonce, Aad::from(aad), data).ok()?;
    serde_json::from_slice(data).ok()
}

// Sealed vault record the launcher sends with the session when this process
// cannot read the launcher's OS keyring (Wine). It is opened with the same
// storage-bound AAD as the keyring record; plaintext never crosses the
// channel and nothing is written to disk or the registry.
#[derive(Clone, PartialEq, Eq)]
struct HandoffMaterial {
    key: Vec<u8>,
    sealed: Vec<u8>,
}

impl Drop for HandoffMaterial {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.key.zeroize();
        self.sealed.zeroize();
    }
}

static HANDOFF: OnceLock<RwLock<Option<HandoffMaterial>>> = OnceLock::new();
static HANDOFF_OPENED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const HANDOFF_KEY_FIELD: &str = "cloud_saves_key_b64";
const HANDOFF_RECORD_FIELD: &str = "cloud_saves_record_b64";
const HANDOFF_SEALED_LIMIT: usize = 4096;

fn handoff_cell() -> &'static RwLock<Option<HandoffMaterial>> {
    HANDOFF.get_or_init(|| RwLock::new(None))
}

/// Parses the sealed storage record the launcher attached to the session
/// document. `Ok(None)` means the launcher attached nothing.
fn parse_handoff(payload: &[u8]) -> Result<Option<HandoffMaterial>, &'static str> {
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return Ok(None);
    };
    let field = |name: &str| {
        document
            .get(name)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let (Some(key), Some(sealed)) = (field(HANDOFF_KEY_FIELD), field(HANDOFF_RECORD_FIELD)) else {
        return Ok(None);
    };
    let decode = |value: &str| STANDARD.decode(value).map_err(|_| "格式无效");
    let material = HandoffMaterial {
        key: decode(key)?,
        sealed: decode(sealed)?,
    };
    if material.key.len() != 32
        || !(28..=HANDOFF_SEALED_LIMIT).contains(&material.sealed.len())
    {
        return Err("长度无效");
    }
    Ok(Some(material))
}

/// Keeps the sealed storage record from the verified session document. A
/// malformed record leaves the keyring path alone.
pub(crate) fn receive_handoff(payload: &[u8]) {
    match parse_handoff(payload) {
        Ok(Some(material)) => {
            *handoff_cell().write() = Some(material);
            log("已从启动器安全通道接收密封的存储凭据");
        }
        Ok(None) => {}
        Err(reason) => crate::bootstrap::xuser_bridge::bridge_warn(&format!(
            "启动器提供的存储凭据{reason}；回退到系统凭据库"
        )),
    }
}

fn connected_config() -> Result<CloudConfig, store::StoreError> {
    let mut config = snapshot();
    let dav = config.webdav.is_configured();
    let s3 = config.s3.is_configured();
    let failed = || s3::io_error("Cloud storage credentials unavailable");
    if !dav && !s3 && config.credential.is_empty() {
        return Ok(config);
    }
    if dav == s3 || config.credential.len() != 101 ||
        !config.credential.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(failed());
    }
    let aad = if dav {
        serde_json::to_vec(&("webdav", &config.credential, &config.webdav.endpoint, &config.webdav.prefix))
    } else {
        let target = &config.s3;
        serde_json::to_vec(&("s3", &config.credential, &target.endpoint, &target.bucket,
            &target.region, &target.prefix, target.path_style))
    }.map_err(|_| failed())?;
    let (key, mut sealed, handed_off): (zeroize::Zeroizing<Vec<u8>>, zeroize::Zeroizing<Vec<u8>>, bool) =
        match handoff_cell().read().clone() {
        Some(mut material) => (
            zeroize::Zeroizing::new(std::mem::take(&mut material.key)),
            zeroize::Zeroizing::new(std::mem::take(&mut material.sealed)),
            true,
        ),
        None => {
            let read = |service| keyring::Entry::new(service, &config.credential)
                .and_then(|entry| entry.get_secret()).map(zeroize::Zeroizing::new).map_err(|_| failed());
            (read("com.bmcbl.app.cloud-saves.key")?, read("com.bmcbl.app.cloud-saves")?, false)
        }
    };
    let (user, password) = open_credentials(&key, &mut sealed, &aad).ok_or_else(failed)?;
    if handed_off && !HANDOFF_OPENED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        log("已用启动器提供的密封凭据解封存储授权");
    }
    if dav {
        config.webdav.username = user;
        config.webdav.password = password;
    } else {
        config.s3.access_key = user;
        config.s3.secret_key = password;
    }
    Ok(config)
}

// Only check the configured root here. User-specific directories are created
// once the game supplies its configuration ID and XUser.
pub(crate) fn check_connection() {
    if !enabled() {
        return;
    }
    let result = connected_config().and_then(|c| if c.webdav.is_configured() {
        let dav = &c.webdav;
        webdav::WebDavBackend::new(&dav.endpoint, &dav.prefix, &dav.username,
            &dav.password, c.quota_bytes).and_then(|remote| remote.probe())
    } else if c.s3.is_configured() {
        let s3 = &c.s3;
        s3::S3Backend::new(&s3.endpoint, &s3.bucket, &s3.region, &s3.prefix,
            &s3.access_key, &s3.secret_key, s3.path_style, c.quota_bytes)
            .and_then(|remote| remote.probe())
    } else {
        std::fs::create_dir_all(&c.root).map_err(store::StoreError::Io)
    });
    match result {
        Ok(()) => log("自定义云存档连接正常"),
        Err(error) => crate::bootstrap::xuser_bridge::bridge_warn(&format!(
            "自定义云存档连接失败，请检查存储设置；游戏访问时将重新连接 ({:#x})", error.hresult()
        )),
    }
}

fn sanitize_component(value: &str) -> String {
    let mut sanitized = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
        if sanitized.len() >= 64 {
            break;
        }
    }
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "default".to_string()
    } else {
        sanitized
    }
}

pub(crate) fn store_for_config(
    configuration_id: &str,
    user_key: &str,
) -> Result<store::Store, store::StoreError> {
    let config = connected_config()?;
    let component = component(&config, configuration_id, user_key)?;
    if config.webdav.is_configured() {
        let scope = if config.webdav.prefix.is_empty() {
            component
        } else {
            format!("{}/{}", config.webdav.prefix, component)
        };
        let backend = webdav::WebDavBackend::new(
            &config.webdav.endpoint,
            &scope,
            &config.webdav.username,
            &config.webdav.password,
            config.quota_bytes,
        )?;
        return Ok(store::Store::new_webdav(config.quota_bytes, backend));
    }
    if config.s3.is_configured() {
        let scope = if config.s3.prefix.is_empty() {
            component
        } else {
            format!("{}/{}", config.s3.prefix, component)
        };
        let backend = s3::S3Backend::new(
            &config.s3.endpoint,
            &config.s3.bucket,
            &config.s3.region,
            &scope,
            &config.s3.access_key,
            &config.s3.secret_key,
            config.s3.path_style,
            config.quota_bytes,
        )?;
        return Ok(store::Store::new_s3(config.quota_bytes, backend));
    }
    let provider_dir = config.root.join(component);
    Ok(store::Store::new(provider_dir, config.quota_bytes))
}

fn component(config: &CloudConfig, configuration_id: &str, user_key: &str) -> Result<String, store::StoreError> {
    let base = sanitize_component(configuration_id.trim());
    if !config.isolate_users {
        return Ok(base);
    }
    let user = user_key.parse::<u64>().ok().filter(|id| *id != 0)
        .ok_or_else(|| s3::io_error("Missing Xbox player identity"))?;
    Ok(format!("{base}/users/{user}"))
}

pub(crate) fn files_folder_for_config(configuration_id: &str, user_key: &str) -> Result<PathBuf, store::StoreError> {
    let config = snapshot();
    Ok(config.root.join(component(&config, configuration_id, user_key)?).join("files"))
}

pub(crate) fn log(message: &str) {
    crate::bootstrap::xuser_bridge::bridge_info(&format!("[cloud-saves] {message}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_material_opens_only_with_its_storage_binding() {
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey};
        let credential = format!("{}-{}", "0".repeat(36), "1".repeat(64));
        let endpoint = "https://dav.example.invalid/";
        let aad = serde_json::to_vec(&("webdav", &credential, endpoint, "bloader")).unwrap();
        let key = [7u8; 32];
        let nonce = [9u8; 12];
        let mut data = serde_json::to_vec(&("sample", "test-only")).unwrap();
        LessSafeKey::new(UnboundKey::new(&ring::aead::AES_256_GCM, &key).unwrap())
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(&aad), &mut data)
            .unwrap();
        // Same wire format as the launcher vault: nonce, then ciphertext and tag.
        let sealed = [nonce.as_slice(), data.as_slice()].concat();
        let mut document = serde_json::json!({ "xbl_xuid": "123" });
        document["cloud_saves_key_b64"] = STANDARD.encode(key).into();
        document["cloud_saves_record_b64"] = STANDARD.encode(&sealed).into();
        assert!(parse_handoff(br#"{"xbl_xuid":"123"}"#).unwrap().is_none());
        let mut malformed = document.clone();
        malformed["cloud_saves_key_b64"] = "AAAA".into();
        assert!(matches!(
            parse_handoff(&serde_json::to_vec(&malformed).unwrap()),
            Err("长度无效")
        ));
        let material = parse_handoff(&serde_json::to_vec(&document).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(material.key, key);
        *handoff_cell().write() = Some(material);

        let previous = {
            let mut cell = config_cell().write();
            let previous = cell.clone();
            cell.webdav.endpoint = endpoint.into();
            cell.credential = credential.clone();
            previous
        };
        let config = connected_config().unwrap();
        assert_eq!(config.webdav.username, "sample");
        assert_eq!(config.webdav.password, "test-only");
        // The same record cannot open for another storage endpoint.
        config_cell().write().webdav.endpoint = "https://other.example.invalid/".into();
        assert!(connected_config().is_err());
        *config_cell().write() = previous;
        *handoff_cell().write() = None;
    }

    #[test]
    fn isolated_saves_require_an_identified_player() {
        let config = CloudConfig::default();
        assert!(component(&config, "game", "default").is_err());
        assert!(component(&config, "game", "0").is_err());
        assert_eq!(component(&config, "game", "42").unwrap(), "game/users/42");
    }

    #[test]
    fn component_sanitization_stays_inside_root() {
        assert_eq!(sanitize_component("00000000-0000-0000-0000-000000000000"), "00000000-0000-0000-0000-000000000000");
        assert_eq!(sanitize_component("../../escape"), ".._.._escape");
        assert_eq!(sanitize_component(""), "default");
        assert!(!sanitize_component(&"a/".repeat(100)).contains('/'));
    }
}
