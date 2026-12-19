// SPDX-License-Identifier: GPL-3.0-or-later
//
// Transactional, folder-backed storage for the custom XGameSave provider.
// Container and blob names are hex-encoded on disk so arbitrary API names
// cannot escape the configured storage root.

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{s3, webdav};

use super::abi::{
    E_FAIL, E_GS_INVALID_CONTAINER_NAME, E_INVALIDARG, HResult, HRESULT_DISK_FULL,
    HRESULT_FILE_NOT_FOUND,
};

const MAX_CONTAINER_NAME_BYTES: usize = 256;
const MAX_BLOB_NAME_BYTES: usize = 1024;
pub(super) const MAX_BLOB_SIZE: usize = 512 * 1024 * 1024;
pub(super) const MAX_UPDATE_SIZE: usize = 512 * 1024 * 1024;

static STORE_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn lock_store() -> MutexGuard<'static, ()> {
    STORE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    InvalidContainerName,
    InvalidBlobName,
    InvalidArgument,
    BlobNotFound,
    BlobTooBig,
    QuotaExceeded,
    Corrupt,
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl StoreError {
    pub fn hresult(&self) -> HResult {
        match self {
            Self::InvalidContainerName => E_GS_INVALID_CONTAINER_NAME,
            Self::InvalidBlobName | Self::InvalidArgument => E_INVALIDARG,
            Self::BlobNotFound => HRESULT_FILE_NOT_FOUND,
            Self::QuotaExceeded => HRESULT_DISK_FULL,
            Self::BlobTooBig | Self::Io(_) | Self::Corrupt => E_FAIL,
        }
    }
}

#[derive(Clone, Debug)]
pub enum UpdateOp {
    Write { name: String, data: Vec<u8> },
    Delete { name: String },
}

impl UpdateOp {
    pub fn name(&self) -> &str {
        match self {
            Self::Write { name, .. } | Self::Delete { name } => name,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ContainerInfo {
    pub name: String,
    pub display_name: String,
    pub blobs: BTreeMap<String, u64>,
    pub modified: u64,
    pub needs_sync: bool,
}

impl ContainerInfo {
    pub fn blob_count(&self) -> u32 {
        self.blobs.len().min(u32::MAX as usize) as u32
    }

    pub fn total_size(&self) -> u64 {
        self.blobs.values().fold(0u64, |total, size| total.saturating_add(*size))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct BlobMeta {
    #[serde(default)]
    pub(super) size: u64,
}

pub(super) fn default_meta_version() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ContainerMeta {
    #[serde(default = "default_meta_version")]
    pub(super) version: u32,
    #[serde(default)]
    pub(super) display_name: String,
    #[serde(default)]
    pub(super) modified: u64,
    #[serde(default)]
    pub(super) needs_sync: bool,
    #[serde(default)]
    pub(super) blobs: BTreeMap<String, BlobMeta>,
}

impl Default for ContainerMeta {
    fn default() -> Self {
        Self {
            version: default_meta_version(),
            display_name: String::new(),
            modified: 0,
            needs_sync: false,
            blobs: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    quota_bytes: u64,
    s3: Option<Arc<s3::S3Backend>>,
    webdav: Option<Arc<webdav::WebDavBackend>>,
}

impl Store {
    pub fn new(root: PathBuf, quota_bytes: u64) -> Self {
        Self {
            root,
            quota_bytes,
            s3: None,
            webdav: None,
        }
    }

    pub fn new_s3(quota_bytes: u64, backend: s3::S3Backend) -> Self {
        let root = PathBuf::from(backend.root_label());
        Self {
            root,
            quota_bytes,
            s3: Some(Arc::new(backend)),
            webdav: None,
        }
    }

    pub fn new_webdav(quota_bytes: u64, backend: webdav::WebDavBackend) -> Self {
        let root = PathBuf::from(backend.root_label());
        Self {
            root,
            quota_bytes,
            s3: None,
            webdav: Some(Arc::new(backend)),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn quota_bytes(&self) -> u64 {
        self.quota_bytes
    }

    pub fn ensure_ready(&self) -> Result<(), StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.ensure_ready();
        }
        if let Some(s3) = &self.s3 {
            return s3.ensure_ready();
        }
        fs::create_dir_all(self.containers_dir())?;
        Ok(())
    }

    fn containers_dir(&self) -> PathBuf {
        self.root.join("containers")
    }

    fn container_dir(&self, container: &str) -> PathBuf {
        self.containers_dir().join(hex_encode(container.as_bytes()))
    }

    fn blobs_dir(&self, container: &str) -> PathBuf {
        self.container_dir(container).join("blobs")
    }

    fn blob_path(&self, container: &str, blob: &str) -> PathBuf {
        self.blobs_dir(container).join(hex_encode(blob.as_bytes()))
    }

    fn read_meta_at(dir: &Path) -> Result<Option<ContainerMeta>, StoreError> {
        let path = dir.join("meta.json");
        if !path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(&path)?;
        let meta = serde_json::from_str::<ContainerMeta>(&content)
            .map_err(|_| StoreError::Corrupt)?;
        Ok(Some(meta))
    }

    fn load_meta_locked(&self, container: &str) -> Result<Option<ContainerMeta>, StoreError> {
        Self::read_meta_at(&self.container_dir(container))
    }

    fn write_meta_locked(dir: &Path, meta: &ContainerMeta) -> Result<(), StoreError> {
        fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec_pretty(meta).map_err(|_| StoreError::Corrupt)?;
        let temp = dir.join("meta.json.tmp");
        {
            let mut file = File::create(&temp)?;
            file.write_all(&bytes)?;
            file.flush()?;
        }
        let target = dir.join("meta.json");
        if let Err(error) = fs::rename(&temp, &target) {
            if target.exists() {
                let _ = fs::remove_file(&target);
                fs::rename(&temp, &target)?;
            } else {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn write_blob_locked(&self, container: &str, blob: &str, data: &[u8]) -> Result<(), StoreError> {
        let dir = self.blobs_dir(container);
        fs::create_dir_all(&dir)?;
        let encoded = hex_encode(blob.as_bytes());
        let temp = dir.join(format!("{encoded}.tmp"));
        let target = dir.join(encoded);
        fs::write(&temp, data)?;
        if let Err(error) = fs::rename(&temp, &target) {
            if target.exists() {
                let _ = fs::remove_file(&target);
                fs::rename(&temp, &target)?;
            } else {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn delete_blob_locked(&self, container: &str, blob: &str) {
        let path = self.blob_path(container, blob);
        let _ = fs::remove_file(path);
    }

    fn total_used_except_locked(&self, skipped_container: Option<&str>) -> Result<u64, StoreError> {
        let base = self.containers_dir();
        if !base.exists() {
            return Ok(0);
        }
        let mut used = 0u64;
        for entry in fs::read_dir(&base)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = decode_container_dir(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            if skipped_container == Some(name.as_str()) {
                continue;
            }
            if let Some(meta) = Self::read_meta_at(&entry.path())? {
                for blob in meta.blobs.values() {
                    used = used.saturating_add(blob.size);
                }
            }
        }
        Ok(used)
    }

    pub fn apply_update(
        &self,
        container: &str,
        display_name: Option<&str>,
        ops: &[UpdateOp],
    ) -> Result<(), StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.apply_update(container, display_name, ops);
        }
        if let Some(s3) = &self.s3 {
            return s3.apply_update(container, display_name, ops);
        }
        validate_container_name(container)?;
        let mut seen = BTreeSet::new();
        let mut update_bytes = 0usize;
        for op in ops {
            let name = op.name();
            validate_blob_name(name)?;
            if !seen.insert(name) {
                return Err(StoreError::InvalidArgument);
            }
            if let UpdateOp::Write { data, .. } = op {
                if data.len() > MAX_BLOB_SIZE {
                    return Err(StoreError::BlobTooBig);
                }
                update_bytes = update_bytes.saturating_add(data.len());
            }
        }
        if update_bytes > MAX_UPDATE_SIZE {
            return Err(StoreError::BlobTooBig);
        }

        let _guard = lock_store();
        let dir = self.container_dir(container);
        let mut meta = Self::read_meta_at(&dir)?.unwrap_or_default();
        if meta.display_name.is_empty() {
            meta.display_name = container.to_string();
        }
        if let Some(display_name) = display_name
            && !display_name.is_empty()
        {
            meta.display_name = display_name.to_string();
        }

        let mut blobs = meta.blobs.clone();
        for op in ops {
            match op {
                UpdateOp::Write { name, data } => {
                    blobs.insert(name.clone(), BlobMeta { size: data.len() as u64 });
                }
                UpdateOp::Delete { name } => {
                    blobs.remove(name);
                }
            }
        }

        let new_total = blobs.values().fold(0u64, |total, blob| {
            total.saturating_add(blob.size)
        });
        let other_total = self.total_used_except_locked(Some(container))?;
        if self.quota_bytes > 0 && other_total.saturating_add(new_total) > self.quota_bytes {
            return Err(StoreError::QuotaExceeded);
        }

        for op in ops {
            if let UpdateOp::Write { name, data } = op {
                self.write_blob_locked(container, name, data)?;
            }
        }
        for op in ops {
            if let UpdateOp::Delete { name } = op {
                self.delete_blob_locked(container, name);
            }
        }

        meta.version = default_meta_version();
        meta.blobs = blobs;
        meta.modified = now_unix();
        meta.needs_sync = false;
        Self::write_meta_locked(&dir, &meta)
    }

    pub fn delete_container(&self, container: &str) -> Result<(), StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.delete_container(container);
        }
        if let Some(s3) = &self.s3 {
            return s3.delete_container(container);
        }
        validate_container_name(container)?;
        let _guard = lock_store();
        let dir = self.container_dir(container);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    pub fn container_info(&self, container: &str) -> Result<Option<ContainerInfo>, StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.container_info(container);
        }
        if let Some(s3) = &self.s3 {
            return s3.container_info(container);
        }
        validate_container_name(container)?;
        let _guard = lock_store();
        let Some(meta) = self.load_meta_locked(container)? else {
            return Ok(None);
        };
        Ok(Some(ContainerInfo {
            name: container.to_string(),
            display_name: if meta.display_name.is_empty() {
                container.to_string()
            } else {
                meta.display_name
            },
            blobs: meta.blobs.into_iter().map(|(name, blob)| (name, blob.size)).collect(),
            modified: meta.modified,
            needs_sync: meta.needs_sync,
        }))
    }

    pub fn enumerate_containers(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<ContainerInfo>, StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.enumerate_containers(prefix);
        }
        if let Some(s3) = &self.s3 {
            return s3.enumerate_containers(prefix);
        }
        let _guard = lock_store();
        let base = self.containers_dir();
        if !base.exists() {
            return Ok(Vec::new());
        }
        let mut containers = Vec::new();
        for entry in fs::read_dir(&base)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = decode_container_dir(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            if let Some(prefix) = prefix
                && !name.starts_with(prefix)
            {
                continue;
            }
            let Some(meta) = Self::read_meta_at(&entry.path())? else {
                continue;
            };
            containers.push(ContainerInfo {
                display_name: if meta.display_name.is_empty() {
                    name.clone()
                } else {
                    meta.display_name
                },
                name,
                blobs: meta.blobs.into_iter().map(|(name, blob)| (name, blob.size)).collect(),
                modified: meta.modified,
                needs_sync: meta.needs_sync,
            });
        }
        containers.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(containers)
    }

    pub fn enumerate_blobs(
        &self,
        container: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<(String, u64)>, StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.enumerate_blobs(container, prefix);
        }
        if let Some(s3) = &self.s3 {
            return s3.enumerate_blobs(container, prefix);
        }
        validate_container_name(container)?;
        let _guard = lock_store();
        let Some(meta) = self.load_meta_locked(container)? else {
            return Ok(Vec::new());
        };
        let mut blobs = meta
            .blobs
            .into_iter()
            .filter(|(name, _)| prefix.is_none_or(|prefix| name.starts_with(prefix)))
            .map(|(name, blob)| (name, blob.size))
            .collect::<Vec<_>>();
        blobs.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(blobs)
    }

    pub fn read_blobs(
        &self,
        container: &str,
        blob_names: &[String],
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.read_blobs(container, blob_names);
        }
        if let Some(s3) = &self.s3 {
            return s3.read_blobs(container, blob_names);
        }
        validate_container_name(container)?;
        let _guard = lock_store();
        let Some(meta) = self.load_meta_locked(container)? else {
            return Err(StoreError::BlobNotFound);
        };
        let mut result = Vec::with_capacity(blob_names.len());
        for name in blob_names {
            validate_blob_name(name)?;
            let Some(expected) = meta.blobs.get(name) else {
                return Err(StoreError::BlobNotFound);
            };
            let path = self.blob_path(container, name);
            let data = match fs::read(&path) {
                Ok(data) => data,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(StoreError::BlobNotFound);
                }
                Err(error) => return Err(error.into()),
            };
            if data.len() as u64 != expected.size {
                return Err(StoreError::Corrupt);
            }
            result.push((name.clone(), data));
        }
        Ok(result)
    }

    pub fn remaining_quota(&self) -> Result<i64, StoreError> {
        if let Some(webdav) = &self.webdav {
            return webdav.remaining_quota();
        }
        if let Some(s3) = &self.s3 {
            return s3.remaining_quota();
        }
        let _guard = lock_store();
        let used = self.total_used_except_locked(None)?;
        if self.quota_bytes == 0 {
            let remaining = disk_free_bytes(&self.root)
                .unwrap_or_else(|| large_fallback_quota().saturating_sub(used));
            return Ok(remaining.min(i64::MAX as u64) as i64);
        }
        let remaining = self.quota_bytes.saturating_sub(used);
        Ok(remaining.min(i64::MAX as u64) as i64)
    }
}

pub(super) const LARGE_FALLBACK_QUOTA: u64 = 1024 * 1024 * 1024 * 1024; // 1 TiB

pub(super) fn large_fallback_quota() -> u64 {
    LARGE_FALLBACK_QUOTA
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        directory: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
}

fn disk_free_bytes(path: &Path) -> Option<u64> {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

pub fn validate_container_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty() || name.len() > MAX_CONTAINER_NAME_BYTES {
        return Err(StoreError::InvalidContainerName);
    }
    Ok(())
}

pub fn validate_blob_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty() || name.len() > MAX_BLOB_NAME_BYTES {
        return Err(StoreError::InvalidBlobName);
    }
    Ok(())
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        decoded.push((high << 4) | low);
    }
    Some(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_container_dir(name: &str) -> Option<String> {
    let bytes = hex_decode(name)?;
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn test_store(quota: u64) -> (Store, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "bloader-cloud-saves-test-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        let store = Store::new(path.clone(), quota);
        store.ensure_ready().unwrap();
        (store, path)
    }

    #[test]
    fn updates_are_transactional_and_round_trip_blobs() {
        let (store, path) = test_store(1024 * 1024);
        let write = UpdateOp::Write {
            name: "level.dat".into(),
            data: vec![1, 2, 3, 4],
        };
        store
            .apply_update("WORLDabc=", Some("My World"), &[write])
            .unwrap();
        let info = store.container_info("WORLDabc=").unwrap().unwrap();
        assert_eq!(info.display_name, "My World");
        assert_eq!(info.blob_count(), 1);
        assert_eq!(info.total_size(), 4);
        assert!(!info.needs_sync);

        let blobs = store
            .read_blobs("WORLDabc=", &["level.dat".into()])
            .unwrap();
        assert_eq!(blobs[0].1, vec![1, 2, 3, 4]);

        let prefix = store.enumerate_containers(Some("WORLD")).unwrap();
        assert_eq!(prefix.len(), 1);
        let blobs_info = store.enumerate_blobs("WORLDabc=", Some("level")).unwrap();
        assert_eq!(blobs_info, vec![("level.dat".to_string(), 4)]);

        store
            .apply_update(
                "WORLDabc=",
                None,
                &[UpdateOp::Delete {
                    name: "level.dat".into(),
                }],
            )
            .unwrap();
        assert_eq!(store.container_info("WORLDabc=").unwrap().unwrap().blob_count(), 0);

        store.delete_container("WORLDabc=").unwrap();
        assert!(store.container_info("WORLDabc=").unwrap().is_none());
        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn rejects_duplicate_ops_and_quota_overruns() {
        let (store, path) = test_store(8);
        let duplicate = [
            UpdateOp::Write {
                name: "a".into(),
                data: vec![0],
            },
            UpdateOp::Delete { name: "a".into() },
        ];
        assert!(matches!(
            store.apply_update("C", None, &duplicate),
            Err(StoreError::InvalidArgument)
        ));
        let too_big = [UpdateOp::Write {
            name: "a".into(),
            data: vec![0; 9],
        }];
        assert!(matches!(
            store.apply_update("C", None, &too_big),
            Err(StoreError::QuotaExceeded)
        ));
        let just_right = [UpdateOp::Write {
            name: "a".into(),
            data: vec![0; 8],
        }];
        store.apply_update("C", None, &just_right).unwrap();
        assert_eq!(store.remaining_quota().unwrap(), 0);
        let other = [UpdateOp::Write {
            name: "b".into(),
            data: vec![1],
        }];
        assert!(matches!(
            store.apply_update("D", None, &other),
            Err(StoreError::QuotaExceeded)
        ));
        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn s3_store_round_trip_when_server_configured() {
        let Ok(endpoint) = std::env::var("BLOADER_TEST_S3_ENDPOINT") else {
            return;
        };
        let scope = format!(
            "bloader/selftest-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        );
        let backend = s3::S3Backend::new(
            &endpoint,
            "minecraft-saves",
            "us-east-1",
            &scope,
            "test",
            "test",
            true,
            1024 * 1024,
        )
        .unwrap();
        let store = Store::new_s3(1024 * 1024, backend);
        store.ensure_ready().unwrap();
        let container = "WORLDs3-test";
        let write = UpdateOp::Write {
            name: "level.dat".into(),
            data: vec![7, 8, 9],
        };
        store
            .apply_update(container, Some("S3 World"), &[write])
            .unwrap();
        let info = store.container_info(container).unwrap().unwrap();
        assert_eq!(info.display_name, "S3 World");
        assert_eq!(info.total_size(), 3);
        let blobs = store
            .read_blobs(container, &["level.dat".into()])
            .unwrap();
        assert_eq!(blobs[0].1, vec![7, 8, 9]);
        let listed = store.enumerate_containers(Some("WORLD")).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, container);
        assert_eq!(store.remaining_quota().unwrap(), 1024 * 1024 - 3);
        store
            .apply_update(
                container,
                None,
                &[UpdateOp::Delete {
                    name: "level.dat".into(),
                }],
            )
            .unwrap();
        assert_eq!(store.container_info(container).unwrap().unwrap().blob_count(), 0);
        store.delete_container(container).unwrap();
        assert!(store.container_info(container).unwrap().is_none());
    }

    #[test]
    fn webdav_store_round_trip_when_server_configured() {
        let Ok(endpoint) = std::env::var("BLOADER_TEST_WEBDAV_ENDPOINT") else {
            return;
        };
        let scope = format!(
            "bloader/selftest-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        );
        let backend = webdav::WebDavBackend::new(
            &endpoint,
            &scope,
            "test",
            "test",
            1024 * 1024,
        )
        .unwrap();
        let store = Store::new_webdav(1024 * 1024, backend);
        store.ensure_ready().unwrap();
        let container = "WORLDdav-test";
        let write = UpdateOp::Write {
            name: "level.dat".into(),
            data: vec![11, 22, 33, 44],
        };
        store
            .apply_update(container, Some("DAV World"), &[write])
            .unwrap();
        let info = store.container_info(container).unwrap().unwrap();
        assert_eq!(info.display_name, "DAV World");
        assert_eq!(info.total_size(), 4);
        let blobs = store
            .read_blobs(container, &["level.dat".into()])
            .unwrap();
        assert_eq!(blobs[0].1, vec![11, 22, 33, 44]);
        let listed = store.enumerate_containers(Some("WORLD")).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, container);
        assert_eq!(store.remaining_quota().unwrap(), 1024 * 1024 - 4);
        store
            .apply_update(
                container,
                None,
                &[UpdateOp::Delete {
                    name: "level.dat".into(),
                }],
            )
            .unwrap();
        assert_eq!(store.container_info(container).unwrap().unwrap().blob_count(), 0);
        store.delete_container(container).unwrap();
        assert!(store.container_info(container).unwrap().is_none());
    }

    #[test]
    fn container_and_blob_names_round_trip_on_disk() {
        let (store, path) = test_store(1024);
        let name = "../weird/name with spaces";
        store
            .apply_update(
                name,
                None,
                &[UpdateOp::Write {
                    name: "blob/../x".into(),
                    data: vec![9],
                }],
            )
            .unwrap();
        assert_eq!(
            store.container_info(name).unwrap().unwrap().total_size(),
            1
        );
        assert!(
            store
                .containers_dir()
                .read_dir()
                .unwrap()
                .all(|entry| entry.unwrap().file_name().to_string_lossy() != name)
        );
        let _ = fs::remove_dir_all(path);
    }
}
