// SPDX-License-Identifier: GPL-3.0-only
//! Unicode boundary for native console/CRT byte streams.
//! The code page describes the producer, not the UI language. A byte sequence
//! without a BOM cannot identify an arbitrary legacy encoding unambiguously.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteSource {
    /// WriteConsoleA / WriteFile targeting an actual Win32 console.
    Console,
    /// CRT stdout/stderr, pipes and external native byte streams.
    Native,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamFormat {
    Undecided,
    Bytes,
    Utf8,
    Utf16Le,
    Utf16Be,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetConsoleOutputCP() -> u32;
    fn GetACP() -> u32;
    fn GetOEMCP() -> u32;
    fn MultiByteToWideChar(
        code_page: u32, flags: u32, input: *const u8, input_len: i32,
        output: *mut u16, output_len: i32,
    ) -> i32;
}

fn explicit_native_code_page() -> Option<u32> {
    static OVERRIDE: OnceLock<Option<u32>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("BLOADER_LOG_CODE_PAGE")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|value| *value != 0)
    })
}

fn decode_code_page(bytes: &[u8], code_page: u32) -> Option<String> {
    if code_page == 0 || bytes.len() > i32::MAX as usize {
        return None;
    }
    unsafe {
        let needed = MultiByteToWideChar(
            code_page, 0, bytes.as_ptr(), bytes.len() as i32,
            std::ptr::null_mut(), 0,
        );
        if needed <= 0 {
            return None;
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(
            code_page, 0, bytes.as_ptr(), bytes.len() as i32,
            wide.as_mut_ptr(), needed,
        );
        (written > 0).then(|| String::from_utf16_lossy(&wide[..written.max(0) as usize]))
    }
}

#[cfg_attr(bloader_optimize, optimize(speed))]
fn decode_utf16(bytes: &[u8], little_endian: bool) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    // Decode the endian-aware code units directly into the owned UTF-8
    // string. The standard lossy decoder preserves lone-surrogate handling.
    let units = bytes.chunks_exact(2).map(|pair| {
        if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        }
    });
    let mut result = String::with_capacity(bytes.len());
    result.extend(char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)));
    Some(result)
}

pub fn decode_bytes(bytes: &[u8], source: ByteSource) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Some(payload) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if let Some(decoded) = decode_utf16(payload, true) {
            return decoded;
        }
    }
    if let Some(payload) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        if let Some(decoded) = decode_utf16(payload, false) {
            return decoded;
        }
    }
    if let Some(payload) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(payload).into_owned();
    }
    // An explicit source code page takes precedence over UTF-8 auto-detection;
    // some legacy byte sequences also happen to be valid UTF-8.
    if source == ByteSource::Native {
        if let Some(page) = explicit_native_code_page() {
            if let Some(decoded) = decode_code_page(bytes, page) {
                return decoded;
            }
        }
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_string();
    }
    let pages = unsafe {
        match source {
            ByteSource::Console => [GetConsoleOutputCP(), GetACP(), GetOEMCP()],
            ByteSource::Native => [
                explicit_native_code_page().unwrap_or_else(|| GetACP()),
                GetConsoleOutputCP(),
                GetOEMCP(),
            ],
        }
    };
    for page in pages {
        if let Some(decoded) = decode_code_page(bytes, page) {
            return decoded;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Stateful line buffering preserves split UTF-8, DBCS, and UTF-16 code units.
pub struct TextLineBuffer {
    pending: Vec<u8>,
    // Bytes already checked for a line ending in the current pending line.
    // For UTF-16 this is always even, leaving a split code unit to the next push.
    scanned: usize,
    format: StreamFormat,
    source: ByteSource,
}

impl TextLineBuffer {
    pub fn new(source: ByteSource) -> Self {
        Self { pending: Vec::new(), scanned: 0, format: StreamFormat::Undecided, source }
    }

    pub fn buffered_len(&self) -> usize {
        self.pending.len()
    }

    fn detect_format(&mut self) {
        if self.format != StreamFormat::Undecided || self.pending.len() < 4 {
            return;
        }
        if self.pending.starts_with(&[0xFF, 0xFE]) {
            self.format = StreamFormat::Utf16Le;
            self.pending.drain(..2);
        } else if self.pending.starts_with(&[0xFE, 0xFF]) {
            self.format = StreamFormat::Utf16Be;
            self.pending.drain(..2);
        } else if self.pending.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.format = StreamFormat::Utf8;
            self.pending.drain(..3);
        } else {
            // A BOM-less UTF-16 stream with mostly ASCII characters has
            // predictable NUL positions. Never reinterpret ordinary UTF-8
            // or DBCS as UTF-16 based on one accidental zero byte.
            let sample = &self.pending[..self.pending.len().min(64)];
            let pairs = sample.len() / 2;
            let even_zero = sample.iter().step_by(2).filter(|byte| **byte == 0).count();
            let odd_zero = sample.iter().skip(1).step_by(2).filter(|byte| **byte == 0).count();
            let likely_le = (pairs >= 2 && odd_zero == pairs && even_zero == 0)
                || (pairs >= 4 && odd_zero * 4 >= pairs * 3 && even_zero == 0);
            let likely_be = (pairs >= 2 && even_zero == pairs && odd_zero == 0)
                || (pairs >= 4 && even_zero * 4 >= pairs * 3 && odd_zero == 0);
            self.format = if likely_le {
                StreamFormat::Utf16Le
            } else if likely_be {
                StreamFormat::Utf16Be
            } else {
                StreamFormat::Bytes
            };
        }
    }

    fn decode_pending(&self, bytes: &[u8]) -> String {
        let mut text = match self.format {
            StreamFormat::Utf16Le => decode_utf16(bytes, true)
                .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned()),
            StreamFormat::Utf16Be => decode_utf16(bytes, false)
                .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned()),
            StreamFormat::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            StreamFormat::Undecided | StreamFormat::Bytes => decode_bytes(bytes, self.source),
        };
        // Reuse the owned decoded text rather than allocating a second copy.
        // Preserve the original order: CR/LF first, then NUL at both ends.
        text.truncate(text.trim_end_matches(['\r', '\n']).len());
        let start = text.len() - text.trim_start_matches('\0').len();
        text.truncate(text.trim_end_matches('\0').len());
        if start >= text.len() {
            return String::new();
        } else if start != 0 {
            text.drain(..start);
        }
        text
    }

    #[cfg_attr(bloader_optimize, optimize(speed))]
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(chunk);
        self.detect_format();
        if self.format == StreamFormat::Undecided {
            return Vec::new();
        }
        let mut result = Vec::new();
        let mut consumed = 0;
        let mut scan = self.scanned;
        let utf16 = matches!(self.format, StreamFormat::Utf16Le | StreamFormat::Utf16Be);
        // Scan each newly available byte or code unit at most once, and
        // compact the pending buffer only once even when a read has many lines.
        while scan < self.pending.len() {
            let end = if utf16 {
                let little = self.format == StreamFormat::Utf16Le;
                self.pending[scan..].chunks_exact(2).position(|pair| {
                    if little {
                        pair == [b'\n', 0]
                    } else {
                        pair == [0, b'\n']
                    }
                }).map(|index| scan + (index + 1) * 2)
            } else {
                self.pending[scan..].iter().position(|byte| *byte == b'\n')
                    .map(|index| scan + index + 1)
            };
            let Some(end) = end else { break };
            result.push(self.decode_pending(&self.pending[consumed..end]));
            consumed = end;
            scan = end;
        }
        self.scanned = if utf16 {
            (self.pending.len() - consumed) & !1
        } else {
            self.pending.len() - consumed
        };
        if consumed != 0 {
            self.pending.drain(..consumed);
        }
        result
    }

    pub fn finish(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        self.detect_format();
        let bytes = std::mem::take(&mut self.pending);
        self.scanned = 0;
        let text = self.decode_pending(&bytes);
        (!text.is_empty()).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_and_utf16_bom_round_trip() {
        assert_eq!(decode_bytes("中文日本語".as_bytes(), ByteSource::Native), "中文日本語");
        assert_eq!(decode_bytes(&[0xEF, 0xBB, 0xBF, 0xE4, 0xB8, 0xAD], ByteSource::Native), "中");
        assert_eq!(decode_bytes(&[0xFF, 0xFE, 0x2D, 0x4E, 0x87, 0x65], ByteSource::Native), "中文");
        assert_eq!(decode_bytes(&[0xFE, 0xFF, 0x4E, 0x2D, 0x65, 0x87], ByteSource::Native), "中文");
    }

    #[test]
    fn windows_multibyte_code_pages() {
        assert_eq!(decode_code_page(&[0xD6, 0xD0, 0xCE, 0xC4], 936).as_deref(), Some("中文"));
        assert_eq!(decode_code_page(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA], 932).as_deref(), Some("日本語"));
    }

    #[test]
    fn preserves_split_multibyte_sequences() {
        let mut decoder = TextLineBuffer::new(ByteSource::Native);
        assert!(decoder.push(&[0xE4, 0xB8]).is_empty());
        assert_eq!(decoder.push(&[0xAD, b'\n']), vec!["中"]);
        let mut utf16 = TextLineBuffer::new(ByteSource::Native);
        assert!(utf16.push(&[0xFF]).is_empty());
        assert!(utf16.push(&[0xFE, 0x2D, 0x4E, 0x0A]).is_empty());
        assert_eq!(utf16.push(&[0]), vec!["中"]);
    }

    #[test]
    fn batched_lines_and_fragmented_tail() {
        let mut decoder = TextLineBuffer::new(ByteSource::Console);
        assert_eq!(decoder.push(b"one\r\ntwo\nthree"), vec!["one", "two"]);
        assert_eq!(decoder.buffered_len(), 5);
        for _ in 0..128 {
            assert!(decoder.push(b"x").is_empty());
        }
        assert_eq!(decoder.push(b"\nlast"), vec![format!("three{}", "x".repeat(128))]);
        assert_eq!(decoder.finish().as_deref(), Some("last"));
        assert_eq!(decoder.buffered_len(), 0);
        assert_eq!(decoder.push(b"again\r\n"), vec!["again"]);
    }

    #[test]
    fn utf16_split_newline_and_malformed_code_unit() {
        for little in [true, false] {
            let mut bytes = if little { vec![0xFF, 0xFE] } else { vec![0xFE, 0xFF] };
            for unit in [b'a' as u16, 0xD800, 10, b'b' as u16, 13, 10, 0x4E2D] {
                bytes.extend_from_slice(&if little { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
            let mut decoder = TextLineBuffer::new(ByteSource::Console);
            let mut lines = Vec::new();
            for byte in bytes {
                lines.extend(decoder.push(&[byte]));
            }
            assert_eq!(lines, vec!["a\u{fffd}", "b"]);
            assert_eq!(decoder.finish().as_deref(), Some("中"));
        }
    }

    #[test]
    fn preserves_crlf_then_nul_trimming_order() {
        let mut decoder = TextLineBuffer::new(ByteSource::Console);
        assert_eq!(decoder.push(b"\xef\xbb\xbf\0a\r\0\n\0\0\n\0b\0\r\n"),
            vec!["a\r", "", "b"]);
        assert_eq!(decoder.finish(), None);
    }

    #[test]
    fn direct_utf16_preserves_surrogates_and_invalid_units() {
        let units: [u16; 10] = [0, 0x4E2D, 0xD83D, 0xDE80, 0xD800, 0xD801, 0xDC00, 0xDC00, 0xFEFF, 10];
        for little in [true, false] {
            let mut raw = Vec::new();
            for unit in units {
                raw.extend_from_slice(&if little { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
            assert_eq!(decode_utf16(&raw, little).unwrap(), String::from_utf16_lossy(&units));
            assert_eq!(decode_utf16(&[], little), Some(String::new()));
            raw.pop();
            assert_eq!(decode_utf16(&raw, little), None);
        }
    }

}
