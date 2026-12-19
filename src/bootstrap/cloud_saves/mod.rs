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

use parking_lot::RwLock;

pub(crate) use abi::CLSID_XGAMESAVE_IMPL;
pub(crate) use provider::query_interface;

const DEFAULT_CLOUD_SAVES_ROOT: &str = "CloudSaves";
const DEFAULT_QUOTA_MB: u64 = 4096;
const MAX_QUOTA_MB: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct S3Settings {
    endpoint: String,
    bucket: String,
    region: String,
    prefix: String,
    access_key: String,
    secret_key: String,
    path_style: bool,
}

impl S3Settings {
    fn is_configured(&self) -> bool {
        !self.endpoint.trim().is_empty() || !self.bucket.trim().is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WebDavSettings {
    endpoint: String,
    username: String,
    password: String,
    prefix: String,
}

impl WebDavSettings {
    fn is_configured(&self) -> bool {
        !self.endpoint.trim().is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CloudConfig {
    enabled: bool,
    root: PathBuf,
    quota_bytes: u64,
    s3: S3Settings,
    webdav: WebDavSettings,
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
            access_key: config.custom_cloud_saves_s3_access_key.trim().to_string(),
            secret_key: config.custom_cloud_saves_s3_secret_key.trim().to_string(),
            path_style: config.custom_cloud_saves_s3_path_style,
        },
        webdav: WebDavSettings {
            endpoint: config.custom_cloud_saves_webdav_endpoint.trim().to_string(),
            username: config.custom_cloud_saves_webdav_username.trim().to_string(),
            password: config.custom_cloud_saves_webdav_password.clone(),
            prefix: config.custom_cloud_saves_webdav_prefix.trim().trim_matches('/').to_string(),
        },
        isolate_users: config.custom_cloud_saves_isolate_users,
    };
    let cell = config_cell();
    let changed = *cell.read() != next;
    if changed {
        if next.webdav.is_configured() {
            log(&format!(
                "config enabled={} backend=webdav endpoint={} prefix={} quota_mb={}",
                next.enabled, next.webdav.endpoint, next.webdav.prefix, quota_mb
            ));
        } else if next.s3.is_configured() {
            log(&format!(
                "config enabled={} backend=s3 endpoint={} bucket={} region={} prefix={} quota_mb={}",
                next.enabled,
                next.s3.endpoint,
                next.s3.bucket,
                next.s3.region,
                next.s3.prefix,
                quota_mb
            ));
        } else {
            log(&format!(
                "config enabled={} backend=folder root={} quota_mb={}",
                next.enabled,
                next.root.display(),
                quota_mb
            ));
        }
    }
    *cell.write() = next;
}

pub(crate) fn enabled() -> bool {
    config_cell().read().enabled
}

fn snapshot() -> CloudConfig {
    config_cell().read().clone()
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
    let config = snapshot();
    let base_component = sanitize_component(configuration_id.trim());
    let component = if config.isolate_users {
        format!("{base_component}/users/{}", sanitize_component(user_key))
    } else {
        base_component
    };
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

pub(crate) fn files_folder_for_config(configuration_id: &str) -> PathBuf {
    let config = snapshot();
    config
        .root
        .join(sanitize_component(configuration_id.trim()))
        .join("files")
}

pub(crate) fn log(message: &str) {
    crate::bootstrap::xuser_bridge::bridge_info(&format!("[cloud-saves] {message}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_sanitization_stays_inside_root() {
        assert_eq!(sanitize_component("00000000-0000-0000-0000-000000000000"), "00000000-0000-0000-0000-000000000000");
        assert_eq!(sanitize_component("../../escape"), ".._.._escape");
        assert_eq!(sanitize_component(""), "default");
        assert!(!sanitize_component(&"a/".repeat(100)).contains('/'));
    }
}
