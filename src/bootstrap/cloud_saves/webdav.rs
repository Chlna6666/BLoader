// SPDX-License-Identifier: GPL-3.0-or-later
//
// WebDAV backend for the custom XGameSave provider. Uses the same object
// layout as the folder/S3 backends and talks directly to the upstream
// collection (PROPFIND Depth:1, MKCOL, GET, PUT, DELETE) with no local cache.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Mutex,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};

use super::{
    s3::{Endpoint, io_error, uri_encode},
    store::{
        BlobMeta, ContainerInfo, ContainerMeta, MAX_BLOB_SIZE, MAX_UPDATE_SIZE, StoreError,
        UpdateOp, default_meta_version, lock_store, validate_blob_name, validate_container_name,
    },
};

const MAX_META_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROPFIND_BYTES: usize = 8 * 1024 * 1024;
const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;

pub struct WebDavBackend {
    endpoint: Endpoint,
    scope: String,
    authorization: Option<String>,
    quota_bytes: u64,
    created_dirs: Mutex<HashSet<String>>,
}

impl Drop for WebDavBackend {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.authorization.zeroize();
    }
}

impl std::fmt::Debug for WebDavBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebDavBackend")
            .field("endpoint", &self.endpoint)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl WebDavBackend {
    pub fn new(
        endpoint_url: &str,
        base_prefix: &str,
        username: &str,
        password: &str,
        quota_bytes: u64,
    ) -> Result<Self, StoreError> {
        let endpoint = Endpoint::parse(endpoint_url)?;
        let scope = base_prefix.trim().trim_matches('/').to_string();
        if scope.split('/').any(|part| {
            part == ".."
                || part == "."
                || part
                    .bytes()
                    .any(|b| b.is_ascii_control() || b == b'\\' || b == b'?')
        }) {
            return Err(io_error("invalid WebDAV prefix"));
        }
        let username = username.trim().to_string();
        let password = password.to_string();
        if username
            .chars()
            .any(|c| c.is_control() || c == ':' || c == '\r' || c == '\n')
            || password.chars().any(|c| c.is_control())
        {
            return Err(io_error("invalid WebDAV credentials"));
        }
        let authorization = if username.is_empty() {
            None
        } else {
            let raw = format!("{username}:{password}");
            Some(format!("Basic {}", STANDARD.encode(raw.as_bytes())))
        };
        Ok(Self {
            endpoint,
            scope,
            authorization,
            quota_bytes,
            created_dirs: Mutex::new(HashSet::new()),
        })
    }

    pub fn root_label(&self) -> String {
        let mut base = self.endpoint.base_path.trim_end_matches('/').to_string();
        if !self.scope.is_empty() {
            base.push('/');
            base.push_str(&self.scope);
        }
        if base.is_empty() {
            base.push('/');
        }
        let default_port = if self.endpoint.https { 443 } else { 80 };
        let port = if self.endpoint.port == default_port {
            String::new()
        } else {
            format!(":{}", self.endpoint.port)
        };
        format!(
            "{}://{}{}{}",
            if self.endpoint.https { "https" } else { "http" },
            self.endpoint.host,
            port,
            base
        )
    }

    fn join_relative(&self, relative: &str) -> String {
        let relative = relative.trim_matches('/');
        if relative.is_empty() {
            self.scope.trim_matches('/').to_string()
        } else if self.scope.trim_matches('/').is_empty() {
            relative.to_string()
        } else {
            format!("{}/{}", self.scope.trim_matches('/'), relative)
        }
    }

    fn encoded_path(&self, full: &str, collection: bool) -> String {
        let mut path = self.endpoint.base_path.trim_end_matches('/').to_string();
        if !path.starts_with('/') {
            if path.is_empty() {
                path.push('/');
            } else {
                path.insert(0, '/');
            }
        }
        if !full.is_empty() {
            if !path.ends_with('/') {
                path.push('/');
            }
            path.push_str(&uri_encode(&full, false));
        }
        if collection && !path.ends_with('/') {
            path.push('/');
        }
        path
    }

    fn decoded_full_path(&self, relative: &str) -> String {
        let base = percent_decode(self.endpoint.base_path.trim_end_matches('/'));
        let full = self.join_relative(relative);
        let mut path = base.trim_end_matches('/').to_string();
        if path.is_empty() {
            path.push('/');
        } else if !path.starts_with('/') {
            path.insert(0, '/');
        }
        if !full.is_empty() {
            if !path.ends_with('/') {
                path.push('/');
            }
            path.push_str(&full);
        }
        path
    }

    fn send_raw(
        &self,
        method: &str,
        full: &str,
        collection: bool,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<super::s3::HttpResponse, StoreError> {
        let path = self.encoded_path(full, collection);
        let mut all_headers: Vec<(&str, String)> = headers.to_vec();
        if let Some(auth) = &self.authorization {
            all_headers.push(("Authorization", auth.clone()));
        }
        self.endpoint.send(
            &self.endpoint.host,
            method,
            &path,
            "",
            &all_headers,
            body,
            limit,
        )
    }

    fn send(
        &self,
        method: &str,
        relative: &str,
        collection: bool,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<super::s3::HttpResponse, StoreError> {
        let full = self.join_relative(relative);
        self.send_raw(method, &full, collection, headers, body, limit)
    }

    fn ensure_dir_chain(&self, relative_dir: &str) -> Result<(), StoreError> {
        let full = self.join_relative(relative_dir);
        let mut accumulated = String::new();
        for segment in full.split('/').filter(|segment| !segment.is_empty()) {
            if !accumulated.is_empty() {
                accumulated.push('/');
            }
            accumulated.push_str(segment);
            if self
                .created_dirs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&accumulated)
            {
                continue;
            }
            let response =
                self.send_raw("MKCOL", &accumulated, true, &[], None, MAX_META_BYTES)?;
            if matches!(response.status, 200 | 201 | 204 | 301 | 405) {
                self.created_dirs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(accumulated.clone());
            } else if response.status == 401 || response.status == 403 {
                return Err(io_error("WebDAV authentication failed"));
            } else {
                return Err(io_error(format!(
                    "WebDAV MKCOL failed with status {}",
                    response.status
                )));
            }
        }
        Ok(())
    }

    fn propfind_dir(
        &self,
        relative_dir: &str,
    ) -> Result<Option<Vec<(String, bool)>>, StoreError> {
        let headers = [
            ("Depth", "1".to_string()),
            ("Content-Type", "application/xml; charset=utf-8".to_string()),
        ];
        let response = self.send(
            "PROPFIND",
            relative_dir,
            true,
            &headers,
            Some(PROPFIND_BODY.as_bytes()),
            MAX_PROPFIND_BYTES,
        )?;
        match response.status {
            207 | 200 => {}
            404 => return Ok(None),
            401 | 403 => return Err(io_error("WebDAV authentication failed")),
            status => {
                return Err(io_error(format!("WebDAV PROPFIND failed with status {status}")))
            }
        }
        let text = std::str::from_utf8(&response.body)
            .map_err(|_| StoreError::Corrupt)?;
        let expected = self
            .decoded_full_path(relative_dir)
            .trim_end_matches('/')
            .to_string();
        let document = roxmltree::Document::parse(text).map_err(|_| StoreError::Corrupt)?;
        let root = document.root_element();
        if !root.tag_name().name().eq_ignore_ascii_case("multistatus") {
            return Err(StoreError::Corrupt);
        }
        let mut children = Vec::new();
        for response_node in root.children().filter(|node| {
            node.is_element() && node.tag_name().name().eq_ignore_ascii_case("response")
        }) {
            let href = response_node
                .descendants()
                .find(|node| {
                    node.is_element() && node.tag_name().name().eq_ignore_ascii_case("href")
                })
                .and_then(|node| node.text());
            let Some(href) = href else { continue };
            let collection = response_node.descendants().any(|node| {
                node.is_element() && node.tag_name().name().eq_ignore_ascii_case("collection")
            });
            let Some(path) = href_path(href) else { continue };
            let trimmed = path.trim_end_matches('/');
            let expected_trimmed = if expected.is_empty() { "/" } else { expected.as_str() };
            if trimmed == expected_trimmed {
                continue;
            }
            let prefix = format!("{expected_trimmed}/");
            let Some(rest) = trimmed.strip_prefix(&prefix) else {
                continue;
            };
            if rest.is_empty() || rest.contains('/') {
                continue;
            }
            let is_collection = collection || path.ends_with('/');
            children.push((rest.to_string(), is_collection));
        }
        Ok(Some(children))
    }

    fn get_object(&self, key: &str, limit: usize) -> Result<Option<Vec<u8>>, StoreError> {
        let response = self.send("GET", key, false, &[], None, limit)?;
        match response.status {
            200 => Ok(Some(response.body)),
            404 => Ok(None),
            401 | 403 => Err(io_error("WebDAV authentication failed")),
            status => Err(io_error(format!("WebDAV GET failed with status {status}"))),
        }
    }

    fn put_object(&self, key: &str, body: &[u8]) -> Result<(), StoreError> {
        if let Some((parent, _)) = key.rsplit_once('/') {
            self.ensure_dir_chain(parent)?;
        }
        let headers = [("Content-Type", "application/octet-stream".to_string())];
        let response = self.send("PUT", key, false, &headers, Some(body), 4 * 1024 * 1024)?;
        if matches!(response.status, 200 | 201 | 204) {
            Ok(())
        } else if response.status == 401 || response.status == 403 {
            Err(io_error("WebDAV authentication failed"))
        } else {
            Err(io_error(format!("WebDAV PUT failed with status {}", response.status)))
        }
    }

    fn delete_object(&self, key: &str) -> Result<(), StoreError> {
        let response = self.send("DELETE", key, false, &[], None, MAX_META_BYTES)?;
        if matches!(response.status, 200 | 202 | 204 | 404) {
            Ok(())
        } else if response.status == 401 || response.status == 403 {
            Err(io_error("WebDAV authentication failed"))
        } else {
            Err(io_error(format!(
                "WebDAV DELETE failed with status {}",
                response.status
            )))
        }
    }

    fn container_prefix(&self, container: &str) -> String {
        format!("containers/{}/", hex_encode(container.as_bytes()))
    }

    fn meta_key(&self, container: &str) -> String {
        format!("{}meta.json", self.container_prefix(container))
    }

    fn blob_key(&self, container: &str, blob: &str) -> String {
        format!(
            "{}blobs/{}",
            self.container_prefix(container),
            hex_encode(blob.as_bytes())
        )
    }

    fn read_meta(&self, container: &str) -> Result<Option<ContainerMeta>, StoreError> {
        match self.get_object(&self.meta_key(container), MAX_META_BYTES)? {
            Some(bytes) => {
                let meta = serde_json::from_slice::<ContainerMeta>(&bytes)
                    .map_err(|_| StoreError::Corrupt)?;
                Ok(Some(meta))
            }
            None => Ok(None),
        }
    }

    fn put_meta(&self, container: &str, meta: &ContainerMeta) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec_pretty(meta).map_err(|_| StoreError::Corrupt)?;
        self.put_object(&self.meta_key(container), &bytes)
    }

    fn container_names(&self) -> Result<Vec<String>, StoreError> {
        let Some(children) = self.propfind_dir("containers/")? else {
            return Ok(Vec::new());
        };
        let mut names = BTreeSet::new();
        for (name, collection) in children {
            if !collection {
                continue;
            }
            let Some(bytes) = hex_decode(&name) else {
                continue;
            };
            let Ok(container) = String::from_utf8(bytes) else {
                continue;
            };
            names.insert(container);
        }
        Ok(names.into_iter().collect())
    }

    fn total_used_except(&self, skipped: Option<&str>) -> Result<u64, StoreError> {
        let mut used = 0u64;
        for name in self.container_names()? {
            if skipped == Some(name.as_str()) {
                continue;
            }
            if let Some(meta) = self.read_meta(&name)? {
                for blob in meta.blobs.values() {
                    used = used.saturating_add(blob.size);
                }
            }
        }
        Ok(used)
    }

    pub(super) fn probe(&self) -> Result<(), StoreError> {
        let response = self.send_raw(
            "PROPFIND", "", true,
            &[("Depth", "0".into()), ("Content-Type", "application/xml; charset=utf-8".into())],
            Some(PROPFIND_BODY.as_bytes()), MAX_PROPFIND_BYTES,
        )?;
        if matches!(response.status, 200 | 207) {
            Ok(())
        } else {
            Err(io_error(format!("WebDAV connection returned HTTP {}", response.status)))
        }
    }

    pub fn ensure_ready(&self) -> Result<(), StoreError> {
        self.ensure_dir_chain("containers/")
    }

    pub fn apply_update(
        &self,
        container: &str,
        display_name: Option<&str>,
        ops: &[UpdateOp],
    ) -> Result<(), StoreError> {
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
        let mut meta = self.read_meta(container)?.unwrap_or_default();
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
        let new_total = blobs
            .values()
            .fold(0u64, |total, blob| total.saturating_add(blob.size));
        let other_total = self.total_used_except(Some(container))?;
        if self.quota_bytes > 0 && other_total.saturating_add(new_total) > self.quota_bytes {
            return Err(StoreError::QuotaExceeded);
        }
        for op in ops {
            if let UpdateOp::Write { name, data } = op {
                self.put_object(&self.blob_key(container, name), data)?;
            }
        }
        for op in ops {
            if let UpdateOp::Delete { name } = op {
                self.delete_object(&self.blob_key(container, name))?;
            }
        }
        meta.version = default_meta_version();
        meta.blobs = blobs;
        meta.modified = super::store::now_unix();
        meta.needs_sync = false;
        self.put_meta(container, &meta)
    }

    pub fn delete_container(&self, container: &str) -> Result<(), StoreError> {
        validate_container_name(container)?;
        let _guard = lock_store();
        if let Some(meta) = self.read_meta(container)? {
            for blob in meta.blobs.keys() {
                self.delete_object(&self.blob_key(container, blob))?;
            }
        }
        self.delete_object(&self.meta_key(container))?;
        Ok(())
    }

    pub fn container_info(&self, container: &str) -> Result<Option<ContainerInfo>, StoreError> {
        validate_container_name(container)?;
        let _guard = lock_store();
        let Some(meta) = self.read_meta(container)? else {
            return Ok(None);
        };
        Ok(Some(ContainerInfo {
            name: container.to_string(),
            display_name: if meta.display_name.is_empty() {
                container.to_string()
            } else {
                meta.display_name
            },
            blobs: meta
                .blobs
                .into_iter()
                .map(|(name, blob)| (name, blob.size))
                .collect(),
            modified: meta.modified,
            needs_sync: meta.needs_sync,
        }))
    }

    pub fn enumerate_containers(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<ContainerInfo>, StoreError> {
        let _guard = lock_store();
        let mut containers = Vec::new();
        for name in self.container_names()? {
            if let Some(prefix) = prefix
                && !name.starts_with(prefix)
            {
                continue;
            }
            let Some(meta) = self.read_meta(&name)? else {
                continue;
            };
            containers.push(ContainerInfo {
                display_name: if meta.display_name.is_empty() {
                    name.clone()
                } else {
                    meta.display_name
                },
                name,
                blobs: meta
                    .blobs
                    .into_iter()
                    .map(|(blob, meta)| (blob, meta.size))
                    .collect(),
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
        validate_container_name(container)?;
        let _guard = lock_store();
        let Some(meta) = self.read_meta(container)? else {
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
        validate_container_name(container)?;
        let _guard = lock_store();
        let Some(meta) = self.read_meta(container)? else {
            return Err(StoreError::BlobNotFound);
        };
        let mut result = Vec::with_capacity(blob_names.len());
        for name in blob_names {
            validate_blob_name(name)?;
            let Some(expected) = meta.blobs.get(name) else {
                return Err(StoreError::BlobNotFound);
            };
            let limit = (expected.size as usize).saturating_add(1).min(MAX_BLOB_SIZE + 1);
            let Some(data) = self.get_object(&self.blob_key(container, name), limit)? else {
                return Err(StoreError::BlobNotFound);
            };
            if data.len() as u64 != expected.size {
                return Err(StoreError::Corrupt);
            }
            result.push((name.clone(), data));
        }
        Ok(result)
    }

    fn server_remaining_quota(&self) -> Option<u64> {
        let headers = [
            ("Depth", "0".to_string()),
            ("Content-Type", "application/xml; charset=utf-8".to_string()),
        ];
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:quota-available-bytes/><d:quota-used-bytes/></d:prop></d:propfind>"#;
        let response = self
            .send("PROPFIND", "", true, &headers, Some(body.as_bytes()), MAX_PROPFIND_BYTES)
            .ok()?;
        if response.status != 207 {
            return None;
        }
        let text = std::str::from_utf8(&response.body).ok()?;
        let document = roxmltree::Document::parse(text).ok()?;
        document
            .descendants()
            .find(|node| {
                node.is_element()
                    && node
                        .tag_name()
                        .name()
                        .eq_ignore_ascii_case("quota-available-bytes")
            })
            .and_then(|node| node.text())
            .and_then(|value| value.trim().parse::<u64>().ok())
    }

    pub fn remaining_quota(&self) -> Result<i64, StoreError> {
        let _guard = lock_store();
        let used = self.total_used_except(None)?;
        if self.quota_bytes == 0 {
            if let Some(available) = self.server_remaining_quota() {
                return Ok(available.min(i64::MAX as u64) as i64);
            }
            let remaining = super::store::large_fallback_quota().saturating_sub(used);
            return Ok(remaining.min(i64::MAX as u64) as i64);
        }
        let remaining = self.quota_bytes.saturating_sub(used);
        Ok(remaining.min(i64::MAX as u64) as i64)
    }
}

fn href_path(href: &str) -> Option<String> {
    let href = href.trim();
    let path = if let Some(rest) = href
        .strip_prefix("http://")
        .or_else(|| href.strip_prefix("https://"))
    {
        match rest.find('/') {
            Some(index) => &rest[index..],
            None => "/",
        }
    } else {
        href
    };
    let path = path.split(['?', '#']).next()?;
    percent_decode_checked(path)
}

fn percent_decode(text: &str) -> String {
    percent_decode_checked(text).unwrap_or_else(|| text.to_string())
}

fn percent_decode_checked(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            output.push((high << 4) | low);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        output.push((high << 4) | low);
    }
    Some(output)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
