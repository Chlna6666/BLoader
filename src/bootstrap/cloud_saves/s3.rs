// SPDX-License-Identifier: GPL-3.0-or-later
//
// Minimal S3-compatible object backend for the custom XGameSave provider.
// Uses the Windows WinHTTP stack (system TLS, no extra TLS crate) and AWS
// Signature Version 4 when access/secret keys are configured. Only the
// operations needed by the folder store layout are implemented:
// ListObjectsV2, GET, PUT, DELETE.

use std::{
    collections::BTreeSet,
    ffi::c_void,
    io,
    ptr,
};

use chrono::Utc;
use sha2::{Digest, Sha256};

use super::store::{
    BlobMeta, ContainerInfo, ContainerMeta, MAX_BLOB_SIZE, MAX_UPDATE_SIZE, StoreError,
    UpdateOp, default_meta_version, lock_store, validate_blob_name, validate_container_name,
};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_FLAG_BYPASS_PROXY_CACHE: u32 = 0x0000_0100;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const MAX_LIST_PAGES: usize = 100;
const MAX_META_BYTES: usize = 8 * 1024 * 1024;
const USER_AGENT: &str = concat!("BLoader/", env!("CARGO_PKG_VERSION"));

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> *mut c_void;
    fn WinHttpConnect(
        session: *mut c_void,
        server: *const u16,
        port: u16,
        reserved: u32,
    ) -> *mut c_void;
    fn WinHttpOpenRequest(
        connection: *mut c_void,
        verb: *const u16,
        path: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept: *const *const u16,
        flags: u32,
    ) -> *mut c_void;
    fn WinHttpSetOption(handle: *mut c_void, option: u32, buffer: *const c_void, size: u32) -> i32;
    fn WinHttpSetTimeouts(
        handle: *mut c_void,
        resolve: i32,
        connect: i32,
        send: i32,
        receive: i32,
    ) -> i32;
    fn WinHttpSendRequest(
        handle: *mut c_void,
        headers: *const u16,
        headers_length: u32,
        optional: *mut c_void,
        optional_length: u32,
        total_length: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(handle: *mut c_void, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        handle: *mut c_void,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        size: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(
        handle: *mut c_void,
        buffer: *mut c_void,
        size: u32,
        read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void, what: &str) -> Result<Self, StoreError> {
        if raw.is_null() {
            Err(io_error(format!("WinHTTP {what} failed")))
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(super) fn io_error(message: impl Into<String>) -> StoreError {
    StoreError::Io(io::Error::new(io::ErrorKind::Other, message.into()))
}

#[derive(Clone, Debug)]
pub(super) struct Endpoint {
    pub(super) https: bool,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) base_path: String,
}

impl Endpoint {
    pub(super) fn parse(raw: &str) -> Result<Self, StoreError> {
        let raw = raw.trim();
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(io_error("S3 endpoint must start with http:// or https://"));
        };
        if !scheme.eq_ignore_ascii_case("https") {
            return Err(io_error("Cloud storage requires HTTPS"));
        }
        let https = true;
        if rest.contains('?') || rest.contains('#') || rest.contains('@') || rest.trim().is_empty() {
            return Err(io_error("S3 endpoint contains unsupported characters"));
        }
        let (authority, base_path) = match rest.find('/') {
            Some(index) => (&rest[..index], rest[index..].trim_end_matches('/').to_string()),
            None => (rest, String::new()),
        };
        let (host, port) = if authority.starts_with('[') {
            let Some(close) = authority.find(']') else {
                return Err(io_error("invalid IPv6 S3 endpoint"));
            };
            let host = &authority[..=close];
            let remainder = &authority[close + 1..];
            let port = if remainder.is_empty() {
                if https { 443 } else { 80 }
            } else if let Some(port) = remainder.strip_prefix(':') {
                port.parse::<u16>()
                    .map_err(|_| io_error("invalid S3 endpoint port"))?
            } else {
                return Err(io_error("invalid S3 endpoint authority"));
            };
            (host.to_string(), port)
        } else if let Some((host_part, port_part)) = authority.rsplit_once(':') {
            if host_part.contains(':') || port_part.is_empty() {
                return Err(io_error("invalid S3 endpoint authority"));
            }
            let port = port_part
                .parse::<u16>()
                .map_err(|_| io_error("invalid S3 endpoint port"))?;
            (host_part.to_string(), port)
        } else {
            (
                authority.to_string(),
                if https { 443 } else { 80 },
            )
        };
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(io_error("invalid S3 endpoint host"));
        }
        if host.contains('\\') || base_path.contains("..") {
            return Err(io_error("invalid S3 endpoint path"));
        }
        Ok(Self {
            https,
            host,
            port,
            base_path,
        })
    }

    fn host_header(&self, connect_host: &str) -> String {
        let default_port = if self.https { 443 } else { 80 };
        if self.port == default_port {
            connect_host.to_string()
        } else {
            format!("{connect_host}:{}", self.port)
        }
    }

    pub(super) fn send(
        &self,
        connect_host: &str,
        method: &str,
        path: &str,
        query: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<HttpResponse, StoreError> {
        let path_query = if query.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{query}")
        };
        let agent = wide(USER_AGENT);
        let server = wide(connect_host);
        let verb = wide(method);
        let object = wide(&path_query);
        let header_block = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>();
        let header_wide = wide(&header_block);

        unsafe {
            let session = Handle::new(
                WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_NO_PROXY,
                    ptr::null(),
                    ptr::null(),
                    0,
                ),
                "open",
            )?;
            if WinHttpSetTimeouts(session.0, 5_000, 5_000, 30_000, 30_000) == 0 {
                return Err(io_error("WinHTTP timeout configuration failed"));
            }
            let connection = Handle::new(
                WinHttpConnect(session.0, server.as_ptr(), self.port, 0),
                "connect",
            )?;
            let flags = WINHTTP_FLAG_BYPASS_PROXY_CACHE | if self.https { WINHTTP_FLAG_SECURE } else { 0 };
            let request = Handle::new(
                WinHttpOpenRequest(
                    connection.0,
                    verb.as_ptr(),
                    object.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    flags,
                ),
                "open request",
            )?;
            // WINHTTP_OPTION_DISABLE_FEATURE: never redirect signed requests or negotiate Windows logins.
            let disabled: u32 = 2 | 4;
            if WinHttpSetOption(request.0, 63, (&disabled as *const u32).cast(), 4) == 0 {
                return Err(io_error("Cannot enforce cloud request policy"));
            }
            let header_len = if header_block.is_empty() {
                0
            } else {
                (header_wide.len() - 1) as u32
            };
            let (optional, optional_len, total_len) = match body {
                Some(bytes) if !bytes.is_empty() => (
                    bytes.as_ptr().cast_mut().cast::<c_void>(),
                    bytes.len() as u32,
                    bytes.len() as u32,
                ),
                _ => (ptr::null_mut(), 0, 0),
            };
            if WinHttpSendRequest(
                request.0,
                if header_len == 0 {
                    ptr::null()
                } else {
                    header_wide.as_ptr()
                },
                header_len,
                optional,
                optional_len,
                total_len,
                0,
            ) == 0
                || WinHttpReceiveResponse(request.0, ptr::null_mut()) == 0
            {
                return Err(io_error(format!(
                    "WinHTTP {method} request failed for {path_query}"
                )));
            }
            let mut status = 0u32;
            let mut status_size = std::mem::size_of::<u32>() as u32;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                ptr::null(),
                (&mut status as *mut u32).cast(),
                &mut status_size,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io_error("WinHTTP response status unavailable"));
            }
            let mut body_bytes = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            loop {
                let mut read = 0u32;
                if WinHttpReadData(
                    request.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut read,
                ) == 0
                {
                    return Err(io_error("WinHTTP response read failed"));
                }
                if read == 0 {
                    break;
                }
                let read = read as usize;
                if read > chunk.len()
                    || body_bytes.len().saturating_add(read) > limit
                {
                    return Err(io_error("S3 response exceeded size limit"));
                }
                body_bytes.extend_from_slice(&chunk[..read]);
            }
            Ok(HttpResponse {
                status,
                body: body_bytes,
            })
        }
    }
}

pub(super) struct HttpResponse {
    pub(super) status: u32,
    pub(super) body: Vec<u8>,
}

pub struct S3Backend {
    endpoint: Endpoint,
    bucket: String,
    region: String,
    base_prefix: String,
    access_key: String,
    secret_key: String,
    path_style: bool,
    quota_bytes: u64,
}

impl Drop for S3Backend {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.access_key.zeroize();
        self.secret_key.zeroize();
    }
}

impl std::fmt::Debug for S3Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Backend")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("base_prefix", &self.base_prefix)
            .finish_non_exhaustive()
    }
}

impl S3Backend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        base_prefix: &str,
        access_key: &str,
        secret_key: &str,
        path_style: bool,
        quota_bytes: u64,
    ) -> Result<Self, StoreError> {
        let endpoint = Endpoint::parse(endpoint)?;
        let bucket = bucket.trim().to_string();
        let region = region.trim().to_string();
        let base_prefix = base_prefix.trim().trim_matches('/').to_string();
        if bucket.is_empty()
            || bucket.len() > 255
            || bucket
                .bytes()
                .any(|b| b.is_ascii_control() || b == b'/' || b == b'\\' || b == b'?')
        {
            return Err(io_error("invalid S3 bucket name"));
        }
        if region.is_empty()
            || region.len() > 64
            || region
                .bytes()
                .any(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            return Err(io_error("invalid S3 region"));
        }
        if base_prefix.split('/').any(|part| {
            part == ".."
                || part == "."
                || part
                    .bytes()
                    .any(|b| b.is_ascii_control() || b == b'\\' || b == b'?')
        }) {
            return Err(io_error("invalid S3 key prefix"));
        }
        let access_key = access_key.trim().to_string();
        let secret_key = secret_key.trim().to_string();
        if access_key.is_empty() != secret_key.is_empty() {
            return Err(io_error("S3 access key and secret key must both be set or both empty"));
        }
        Ok(Self {
            endpoint,
            bucket,
            region,
            base_prefix,
            access_key,
            secret_key,
            path_style,
            quota_bytes,
        })
    }

    pub fn root_label(&self) -> String {
        if self.path_style {
            if self.base_prefix.is_empty() {
                format!("s3://{}/{}", self.endpoint.host, self.bucket)
            } else {
                format!(
                    "s3://{}/{}/{}",
                    self.endpoint.host, self.bucket, self.base_prefix
                )
            }
        } else if self.base_prefix.is_empty() {
            format!("s3://{}.{}", self.bucket, self.endpoint.host)
        } else {
            format!("s3://{}.{}/{}", self.bucket, self.endpoint.host, self.base_prefix)
        }
    }

    fn scope(&self) -> String {
        if self.base_prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.base_prefix)
        }
    }

    fn containers_prefix(&self) -> String {
        format!("{}containers/", self.scope())
    }

    fn container_prefix(&self, container: &str) -> String {
        format!("{}containers/{}/", self.scope(), hex_encode(container.as_bytes()))
    }

    fn meta_key(&self, container: &str) -> String {
        format!("{}meta.json", self.container_prefix(container))
    }

    fn blobs_key(&self, container: &str) -> String {
        format!("{}blobs/", self.container_prefix(container))
    }

    fn blob_key(&self, container: &str, blob: &str) -> String {
        format!("{}{}", self.blobs_key(container), hex_encode(blob.as_bytes()))
    }

    fn connect_host(&self) -> String {
        if self.path_style {
            self.endpoint.host.clone()
        } else {
            format!("{}.{}", self.bucket, self.endpoint.host)
        }
    }

    fn request_path(&self, key: Option<&str>) -> String {
        let mut path = self.endpoint.base_path.clone();
        if self.path_style {
            path.push('/');
            path.push_str(&uri_encode(&self.bucket, false));
        }
        if let Some(key) = key
            && !key.is_empty()
        {
            path.push('/');
            path.push_str(&uri_encode(key, true));
        }
        if path.is_empty() {
            path.push('/');
        }
        path
    }

    fn signed_headers(
        &self,
        method: &str,
        path: &str,
        query: &str,
        host_header: &str,
        payload_hash: &str,
    ) -> Vec<(&'static str, String)> {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let mut headers = vec![
            ("x-amz-date", amz_date.clone()),
            ("x-amz-content-sha256", payload_hash.to_string()),
        ];
        if !self.access_key.is_empty() && !self.secret_key.is_empty() {
            let canonical_headers = format!(
                "host:{host_header}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n"
            );
            let signed_headers = "host;x-amz-content-sha256;x-amz-date";
            let canonical_request = format!(
                "{method}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
            );
            let string_to_sign = format!(
                "AWS4-HMAC-SHA256\n{amz_date}\n{date_stamp}/{}/s3/aws4_request\n{}",
                self.region,
                sha256_hex(canonical_request.as_bytes())
            );
            let k_date = hmac_sha256(
                format!("AWS4{}", self.secret_key).as_bytes(),
                date_stamp.as_bytes(),
            );
            let k_region = hmac_sha256(&k_date, self.region.as_bytes());
            let k_service = hmac_sha256(&k_region, b"s3");
            let k_signing = hmac_sha256(&k_service, b"aws4_request");
            let signature = hex_bytes(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
            headers.push((
                "authorization",
                format!(
                    "AWS4-HMAC-SHA256 Credential={}/{date_stamp}/{}/s3/aws4_request, SignedHeaders={signed_headers}, Signature={signature}",
                    self.access_key, self.region
                ),
            ));
        }
        headers
    }

    fn send(
        &self,
        method: &str,
        key: Option<&str>,
        query_pairs: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<HttpResponse, StoreError> {
        let path = self.request_path(key);
        let query = canonical_query(query_pairs);
        let connect_host = self.connect_host();
        let host_header = self.endpoint.host_header(&connect_host);
        let payload_hash = match body {
            Some(bytes) if !bytes.is_empty() => sha256_hex(bytes),
            _ => EMPTY_SHA256.to_string(),
        };
        let headers = self.signed_headers(method, &path, &query, &host_header, &payload_hash);
        self.endpoint.send(
            &connect_host,
            method,
            &path,
            &query,
            &headers,
            body,
            limit,
        )
    }

    fn list_keys_page(
        &self,
        prefix: &str,
        token: Option<&str>,
    ) -> Result<(Vec<String>, Option<String>), StoreError> {
        let mut pairs = vec![("list-type", "2"), ("prefix", prefix)];
        if let Some(token) = token {
            pairs.push(("continuation-token", token));
        }
        let response = self.send("GET", None, &pairs, None, MAX_META_BYTES)?;
        if response.status != 200 {
            return Err(io_error(format!(
                "S3 ListObjectsV2 failed with status {}",
                response.status
            )));
        }
        parse_list_response(&response.body)
    }

    fn list_keys(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        let mut seen_tokens = BTreeSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let (page, next) = self.list_keys_page(prefix, token.as_deref())?;
            keys.extend(page);
            let Some(next) = next else {
                return Ok(keys);
            };
            if !seen_tokens.insert(next.clone()) {
                return Err(io_error("S3 list continuation token repeated"));
            }
            token = Some(next);
        }
        Err(io_error("S3 list pagination limit exceeded"))
    }

    fn get_object(&self, key: &str, limit: usize) -> Result<Option<Vec<u8>>, StoreError> {
        let response = self.send("GET", Some(key), &[], None, limit)?;
        match response.status {
            200 => Ok(Some(response.body)),
            404 => Ok(None),
            status => Err(io_error(format!("S3 GET failed with status {status}"))),
        }
    }

    fn put_object(&self, key: &str, body: &[u8]) -> Result<(), StoreError> {
        let response = self.send("PUT", Some(key), &[], Some(body), 4 * 1024 * 1024)?;
        if (200..300).contains(&response.status) {
            Ok(())
        } else {
            Err(io_error(format!("S3 PUT failed with status {}", response.status)))
        }
    }

    fn delete_object(&self, key: &str) -> Result<(), StoreError> {
        let response = self.send("DELETE", Some(key), &[], None, MAX_META_BYTES)?;
        if (200..300).contains(&response.status) || response.status == 404 {
            Ok(())
        } else {
            Err(io_error(format!(
                "S3 DELETE failed with status {}",
                response.status
            )))
        }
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
        let prefix = self.containers_prefix();
        let keys = self.list_keys(&prefix)?;
        let mut names = BTreeSet::new();
        for key in keys {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            let Some(hex) = rest.strip_suffix("/meta.json") else {
                continue;
            };
            if hex.contains('/') {
                continue;
            }
            let Some(bytes) = hex_decode(hex) else {
                continue;
            };
            let Ok(name) = String::from_utf8(bytes) else {
                continue;
            };
            names.insert(name);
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
        let response = self.send("GET", None, &[
            ("list-type", "2"), ("prefix", self.base_prefix.as_str()), ("max-keys", "1"),
        ], None, MAX_META_BYTES)?;
        if response.status != 200 {
            return Err(io_error(format!("S3 connection returned HTTP {}", response.status)));
        }
        parse_list_response(&response.body).map(|_| ())
    }

    pub fn ensure_ready(&self) -> Result<(), StoreError> {
        let _ = self.list_keys_page(&self.containers_prefix(), None)?;
        Ok(())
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
        let prefix = self.container_prefix(container);
        let keys = self.list_keys(&prefix)?;
        for key in keys {
            self.delete_object(&key)?;
        }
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

    pub fn remaining_quota(&self) -> Result<i64, StoreError> {
        let _guard = lock_store();
        let used = self.total_used_except(None)?;
        let budget = if self.quota_bytes == 0 {
            super::store::large_fallback_quota()
        } else {
            self.quota_bytes
        };
        let remaining = budget.saturating_sub(used);
        Ok(remaining.min(i64::MAX as u64) as i64)
    }
}

fn parse_list_response(body: &[u8]) -> Result<(Vec<String>, Option<String>), StoreError> {
    let text = std::str::from_utf8(body).map_err(|_| StoreError::Corrupt)?;
    let document = roxmltree::Document::parse(text).map_err(|_| StoreError::Corrupt)?;
    let root = document.root_element();
    if root.tag_name().name() != "ListBucketResult" {
        return Err(io_error("unexpected S3 ListObjectsV2 response"));
    }
    let mut keys = Vec::new();
    let mut truncated = false;
    let mut next = None;
    for child in root.children().filter(|node| node.is_element()) {
        match child.tag_name().name() {
            "Contents" => {
                if let Some(key) = child
                    .children()
                    .find(|node| node.is_element() && node.tag_name().name() == "Key")
                    .and_then(|node| node.text())
                {
                    keys.push(key.to_string());
                }
            }
            "IsTruncated" => {
                truncated = child
                    .text()
                    .map(|text| text.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
            }
            "NextContinuationToken" => {
                next = child.text().map(str::to_string);
            }
            _ => {}
        }
    }
    if truncated && next.is_none() {
        return Err(io_error("S3 truncated list without continuation token"));
    }
    Ok((keys, if truncated { next } else { None }))
}

fn canonical_query(pairs: &[(&str, &str)]) -> String {
    let mut encoded = pairs
        .iter()
        .map(|(key, value)| (uri_encode(key, true), uri_encode(value, true)))
        .collect::<Vec<_>>();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub(super) fn uri_encode(text: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && byte == b'/')
        {
            output.push(byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    output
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

fn hex_bytes(bytes: &[u8]) -> String {
    hex_encode(bytes)
}

fn sha256_hex(data: &[u8]) -> String {
    hex_bytes(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_key = [0x36u8; 64];
    let mut outer_key = [0x5cu8; 64];
    for index in 0..64 {
        inner_key[index] ^= key_block[index];
        outer_key[index] ^= key_block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_key);
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_key);
    outer.update(inner_hash);
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_requires_https() {
        assert!(Endpoint::parse("http://127.0.0.1:9000").is_err());
        let remote = Endpoint::parse("https://s3.example.com/base/").unwrap();
        assert!(remote.https);
        assert_eq!(remote.port, 443);
        assert_eq!(remote.base_path, "/base");
        assert_eq!(remote.host_header("s3.example.com"), "s3.example.com");
        assert!(Endpoint::parse("ftp://example.com").is_err());
    }

    #[test]
    fn canonical_query_and_uri_encoding_match_s3_rules() {
        assert_eq!(uri_encode("a/b c", true), "a%2Fb%20c");
        assert_eq!(uri_encode("a/b c", false), "a/b%20c");
        assert_eq!(
            canonical_query(&[("prefix", "bloader/a b/"), ("list-type", "2")]),
            "list-type=2&prefix=bloader%2Fa%20b%2F"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case_2() {
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";
        assert_eq!(
            hex_bytes(&hmac_sha256(key, data)),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }
}
