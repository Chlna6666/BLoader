// SPDX-License-Identifier: GPL-3.0-or-later

use base64::{Engine as _, engine::general_purpose::STANDARD};
use core::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle as PipeHandle};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{mem, ptr, time::{SystemTime, UNIX_EPOCH}};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::{
    abi::{
        XUserLocalId, XUSER_AGE_GROUP_ADULT, XUSER_AGE_GROUP_CHILD,
        XUSER_AGE_GROUP_TEEN, XUSER_AGE_GROUP_UNKNOWN,
    },
    crypto::SigningKey,
};

const PIPE_MAGIC: &[u8; 8] = b"BMCBLXU1";
const STDIN_MAGIC: &[u8; 8] = b"BMCBLXU2";
const STDIN_VERSION: u32 = 2;
const STDIN_CHANNEL_PIPE: u32 = 1;
const CHANNEL_ABSTRACT_SOCKET: u32 = 2;
const STDIN_HEADER_SIZE: usize = 80;
const STDIN_TRANSPORT_ENV: &str = "BMCBL_XUSER_TRANSPORT";
const STDIN_TRANSPORT_VALUE: &str = "stdin-v2";
const STDERR_TRANSPORT_VALUE: &str = "stderr-v3";
const SOCKET_TRANSPORT_VALUE: &str = "stderr-v4";
const SOCKET_INTRO_MAGIC: &[u8; 8] = b"BMCBLXU3";
const SOCKET_KEY_SIZE: usize = 32;
const SOCKET_CONNECT_DEADLINE_SECONDS: u64 = 15;
const STDIN_READ_DEADLINE_SECONDS: u64 = 10;
const PIPE_VERSION: u32 = 1;
const PIPE_HEADER_SIZE: usize = 80;
const MAX_PAYLOAD_SIZE: usize = 256 * 1024;
const MIN_TOKEN_REMAINING_SECONDS: u64 = 30;
const MAX_GAMER_PICTURE_BYTES: usize = 128 * 1024;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

const GENERIC_READ: u32 = 0x8000_0000;
const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;

const XBOX_LIVE_RP: &str = "http://xboxlive.com";
const PLAYFAB_RP: &str = "https://b980a380.minecraft.playfabapi.com/";
const MULTIPLAYER_RP: &str = "https://multiplayer.minecraft.net/";
const REALMS_RP: &str = "https://pocket.realms.minecraft.net/";
const LICENSING_RP: &str = "http://licensing.xboxlive.com";
const ACHIEVEMENTS_RP: &str = "https://achievements.xboxlive.com";

#[repr(C)]
struct ProcessEntry32W {
    size: u32,
    usage: u32,
    process_id: u32,
    default_heap_id: usize,
    module_id: u32,
    threads: u32,
    parent_process_id: u32,
    priority_class_base: i32,
    flags: u32,
    exe_file: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcessId() -> u32;
    fn CreateFileW(
        name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *mut c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: *mut c_void,
    ) -> *mut c_void;
    fn ReadFile(
        file: *mut c_void,
        buffer: *mut c_void,
        bytes_to_read: u32,
        bytes_read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetNamedPipeServerProcessId(pipe: *mut c_void, server_process_id: *mut u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
    fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
    fn GetStdHandle(std_handle: u32) -> *mut c_void;
    fn GetFileType(handle: *mut c_void) -> u32;
    fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
    fn PeekNamedPipe(
        pipe: *mut c_void,
        buffer: *mut c_void,
        size: u32,
        read: *mut u32,
        available: *mut u32,
        remaining: *mut u32,
    ) -> i32;
    fn Sleep(milliseconds: u32);
}

struct OwnedHandle(*mut c_void);

impl OwnedHandle {
    fn new(handle: *mut c_void) -> Option<Self> {
        (!handle.is_null() && handle as isize != -1).then_some(Self(handle))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 as isize != -1 {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct TokenRecord {
    pub token: String,
    pub user_hash: String,
    pub relying_party: String,
    #[zeroize(skip)]
    pub expires_at: u64,
}

pub struct Session {
    pub xuid: u64,
    pub local_id: XUserLocalId,
    pub gamertag: String,
    pub modern_gamertag: Option<String>,
    pub modern_gamertag_suffix: Option<String>,
    pub unique_modern_gamertag: Option<String>,
    pub age_group: u32,
    pub privileges: Vec<u32>,
    pub tokens: Vec<TokenRecord>,
    pub signing_key: SigningKey,
    pub gamer_picture_png: Option<Vec<u8>>,
}

unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    pub fn token_for_relying_party(&self, relying_party: &str) -> Option<&TokenRecord> {
        if relying_party == XBOX_LIVE_RP
            && let Some(xsts) = self
                .tokens
                .iter()
                .find(|token| token.relying_party == ACHIEVEMENTS_RP)
        {
            return Some(xsts);
        }
        self.tokens
            .iter()
            .find(|token| token.relying_party == relying_party)
    }
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct WireDocument {
    ecc_private_blob_b64: String,
    xbl_xuid: String,
    xbl_gamertag: String,
    #[serde(default)]
    xbl_age_group: Option<String>,
    #[serde(default)]
    xbl_privileges: Option<String>,
    #[serde(default)]
    xbl_modern_gamertag: Option<String>,
    #[serde(default)]
    xbl_modern_gamertag_suffix: Option<String>,
    #[serde(default)]
    xbl_unique_modern_gamertag: Option<String>,

    xbl_token: String,
    xbl_uhs: String,
    xbl_token_expiry_epoch: String,

    #[serde(default)]
    achievements_token: Option<String>,
    #[serde(default)]
    achievements_uhs: Option<String>,
    #[serde(default)]
    achievements_expiry_epoch: Option<String>,

    sisu_token: String,
    sisu_uhs: String,
    #[serde(default)]
    sisu_rp: Option<String>,
    sisu_expiry_epoch: String,

    mp_token: String,
    mp_uhs: String,
    #[serde(default)]
    mp_rp: Option<String>,
    mp_expiry_epoch: String,

    realms_token: String,
    realms_uhs: String,
    #[serde(default)]
    realms_rp: Option<String>,
    realms_expiry_epoch: String,

    #[serde(default)]
    lic_token: Option<String>,
    #[serde(default)]
    lic_uhs: Option<String>,
    #[serde(default)]
    lic_rp: Option<String>,
    #[serde(default)]
    lic_expiry_epoch: Option<String>,

    #[serde(default)]
    gamer_picture_b64: Option<String>,
}

// One authenticated connection per game process. Never reopen a named pipe
// after disconnect: only the verified launch parent may supply updates.
pub(super) struct Updates {
    pipe: PipeHandle,
    server_pid: u32,
}

impl Updates {
    fn read(&self) -> Result<(Session, Vec<u8>), String> {
        let payload = read_frame(self.pipe.as_raw_handle(), self.server_pid)?;
        let session = parse_session(&payload)?;
        Ok((session, payload))
    }

    pub(super) fn listen(self) {
        if let Err(error) = std::thread::Builder::new()
            .name("bloader-account".into())
            .spawn(move || {
                loop {
                    match self.read() {
                        Ok((next, mut payload)) => {
                            if super::host_runtime_handles_xuser() {
                                match super::forward_session_to_runtime(&payload) {
                                    Ok(true) => super::bridge_info(
                                        "已将更新后的托管会话转交给进程内 Rust xgameruntime.dll",
                                    ),
                                    Ok(false) => {
                                        super::bridge_warn(
                                            "当前 xgameruntime.dll 未导出 XGameRuntimeSetHostSession；回退到 BLoader 内置 XUser 桥接更新",
                                        );
                                        super::xuser::replace_session(next);
                                    }
                                    Err(error) => super::bridge_warn(&format!(
                                        "托管会话更新转交给 xgameruntime.dll 失败；回退到 BLoader 内置 XUser 桥接更新 | reason={error}"
                                    )),
                                }
                            } else {
                                super::xuser::replace_session(next);
                            }
                            payload.zeroize();
                        }
                        Err(error) => {
                            super::bridge_info(&format!("账号更新通道已关闭 | reason={error}"));
                            break;
                        }
                    }
                }
            })
        {
            super::bridge_warn(&format!("无法启动账号更新监听 | reason={error}"));
        }
    }
}

pub(super) struct ReceivedSession {
    pub(super) session: Session,
    pub(super) updates: Option<Updates>,
    pub(super) raw_payload: Option<Zeroizing<Vec<u8>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PipeTransport {
    Stdin,
    Stderr,
    Socket,
}

fn pipe_transport() -> Option<PipeTransport> {
    let value = std::env::var_os(STDIN_TRANSPORT_ENV)?;
    if value == STDERR_TRANSPORT_VALUE {
        return Some(PipeTransport::Stderr);
    }
    if value == SOCKET_TRANSPORT_VALUE {
        return Some(PipeTransport::Socket);
    }
    if value == STDIN_TRANSPORT_VALUE {
        return Some(PipeTransport::Stdin);
    }
    None
}

/// Reads the intro frame (magic + name length + abstract name + one-time key)
/// from the game's anonymous stderr pipe. The launcher pre-fills the frame
/// before spawn, UMU/Proton forwards the game's stderr into that pipe, and
/// BLoader reopens its own fd 2 read-only through procfs to reach the bytes.
/// After the frame is consumed the reopened descriptor keeps draining runner
/// stderr for the lifetime of the process so writers can never block.
fn read_socket_intro() -> Result<(Vec<u8>, [u8; SOCKET_KEY_SIZE]), String> {
    disable_wine_dumpable();
    let fd = open_proc_stderr_read_only()?;
    let result = read_intro_from_fd(fd);
    match result {
        Ok(frame) => {
            start_stderr_drain(fd);
            Ok(frame)
        }
        Err(error) => {
            unsafe { host_close(fd) };
            Err(error)
        }
    }
}

fn read_intro_from_fd(fd: i32) -> Result<(Vec<u8>, [u8; SOCKET_KEY_SIZE]), String> {
    // The launcher wrote the frame in a single write before spawn, so it is
    // already first in the pipe buffer; read it exactly to avoid consuming
    // runner stderr bytes that follow it.
    let deadline = now_epoch().saturating_add(STDIN_READ_DEADLINE_SECONDS);
    let mut magic = [0u8; 8];
    read_fd_exact(fd, &mut magic, deadline)?;
    if magic != *SOCKET_INTRO_MAGIC {
        return Err("credential socket intro frame magic not found in stderr".to_string());
    }
    let mut length = [0u8; 2];
    read_fd_exact(fd, &mut length, deadline)?;
    let name_len = u16::from_le_bytes(length) as usize;
    if name_len == 0 || name_len > 108 {
        return Err("invalid credential socket name length".to_string());
    }
    let mut body = vec![0u8; name_len + SOCKET_KEY_SIZE];
    read_fd_exact(fd, &mut body, deadline)?;
    let name = body[..name_len].to_vec();
    let mut key = [0u8; SOCKET_KEY_SIZE];
    key.copy_from_slice(&body[name_len..]);
    Ok((name, key))
}

fn read_fd_exact(fd: i32, output: &mut [u8], deadline: u64) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < output.len() {
        let now = now_epoch();
        if now >= deadline {
            return Err("timed out waiting for credential stderr intro frame".to_string());
        }
        let wait_ms = (deadline - now).saturating_mul(1000).min(1000) as i32;
        let ready = unsafe { host_poll_readable(fd, wait_ms) };
        if ready < 0 {
            let errno = (-ready) as i32;
            if errno == 4 {
                continue;
            }
            return Err(format!(
                "poll credential stderr pipe failed: {}",
                std::io::Error::from_raw_os_error(errno)
            ));
        }
        if ready == 0 {
            continue;
        }
        let read =
            unsafe { host_read(fd, output[offset..].as_mut_ptr().cast(), output.len() - offset) };
        if read < 0 {
            let errno = (-read) as i32;
            if errno == 4 {
                continue;
            }
            return Err(format!(
                "read credential stderr pipe failed: {}",
                std::io::Error::from_raw_os_error(errno)
            ));
        }
        if read == 0 {
            return Err("credential stderr pipe closed before intro frame completed".to_string());
        }
        offset += read as usize;
    }
    Ok(())
}

/// Drains runner/game stderr for the process lifetime. The launcher process
/// may exit after spawning the game, so BLoader itself owns the read side of
/// the anonymous stderr pipe once the intro frame has been consumed.
fn start_stderr_drain(fd: i32) {
    let _ = std::thread::Builder::new()
        .name("compat-stderr".into())
        .spawn(move || {
            let mut sink = CompatStderrLog::open();
            let mut pending: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 512];
            loop {
                let read = unsafe { host_read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                if read < 0 {
                    if (-read) as i32 == 4 {
                        continue;
                    }
                    break;
                }
                if read == 0 {
                    break;
                }
                pending.extend_from_slice(&chunk[..read as usize]);
                while let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = pending.drain(..=position).collect();
                    sink.write_line(&line);
                }
                if pending.len() > 4 * 1024 {
                    sink.write_line(&pending);
                    pending.clear();
                }
            }
            if !pending.is_empty() {
                sink.write_line(&pending);
            }
            unsafe { host_close(fd) };
        });
}

/// Bounded append-only capture of raw compatibility-runner stderr.
///
/// This intentionally bypasses BLoader's structured logger: the console sink
/// can resolve to the process's stderr handle, which is the very pipe being
/// drained, so logging from the drain thread would feed back into the pipe
/// and deadlock once its small buffer fills.
struct CompatStderrLog {
    file: Option<std::fs::File>,
    written: usize,
}

impl CompatStderrLog {
    const LIMIT: usize = 2 * 1024 * 1024;
    const PATH: &'static str = "logs/bloader/compat-stderr.log";

    fn open() -> Self {
        if let Some(parent) = std::path::Path::new(Self::PATH).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Start fresh for each launch so the bounded capture never grows
        // across launches.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(Self::PATH)
            .ok();
        Self { file, written: 0 }
    }

    fn write_line(&mut self, line: &[u8]) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            return;
        }
        if self.written >= Self::LIMIT {
            return;
        }
        use std::io::Write as _;
        let _ = file.write_all(text.as_bytes());
        let _ = file.write_all(b"\n");
        self.written = self.written.saturating_add(text.len() + 1);
    }
}

/// Connects to the launcher's abstract Unix socket through raw Linux syscalls
/// (BLoader runs inside Wine on Linux as a native x86-64 process even though
/// the build targets the Windows ABI), proves possession of the one-time key,
/// and receives the framed session payload.
fn receive_session_over_socket() -> Result<ReceivedSession, String> {
    const AF_UNIX: i32 = 1;
    const SOCK_STREAM: i32 = 1;

    let (name, key) = read_socket_intro()?;
    #[repr(C)]
    struct SockAddrUn {
        family: u16,
        path: [u8; 108],
    }
    // Abstract namespace address: exactly one leading NUL byte. The launcher
    // sends the raw name without it; tolerate a legacy leading NUL.
    let trimmed = match name.as_slice() {
        [0, rest @ ..] => rest,
        rest => rest,
    };
    let mut address = Vec::with_capacity(1 + trimmed.len());
    address.push(0);
    address.extend_from_slice(trimmed);
    let mut sockaddr = SockAddrUn { family: AF_UNIX as u16, path: [0; 108] };
    for (index, byte) in address.iter().enumerate() {
        if index >= sockaddr.path.len() {
            break;
        }
        sockaddr.path[index] = *byte;
    }
    let address_len = (2 + address.len()) as u32;
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(SOCKET_CONNECT_DEADLINE_SECONDS);
    let fd = loop {
        let fd = unsafe { host_socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(format!(
                "create credential socket failed: {}",
                host_result_error(fd as i64)
            ));
        }
        let connected = unsafe {
            host_connect(fd, (&sockaddr as *const SockAddrUn).cast(), address_len)
        };
        if connected == 0 {
            break fd;
        }
        let error = host_result_error(connected as i64);
        unsafe { host_close(fd) };
        // The launcher's listener appears right after spawn; retry briefly.
        if std::time::Instant::now() > deadline {
            return Err(format!("connect credential socket failed: {error}"));
        }
        unsafe { Sleep(100) };
    };
    let result = (|| {
        let mut sent = 0usize;
        while sent < key.len() {
            let written =
                unsafe { host_send(fd, key[sent..].as_ptr().cast(), key.len() - sent, 0) };
            if written < 0 {
                return Err(format!(
                    "send credential handshake failed: {}",
                    host_result_error(written as i64)
                ));
            }
            sent += written as usize;
        }
        let mut header = [0u8; 80];
        recv_exact(fd, &mut header)?;
        if &header[..8] != STDIN_MAGIC {
            return Err("invalid session frame magic over socket".to_string());
        }
        let version = read_u32(&header, 8);
        let channel = read_u32(&header, 12);
        let issued_at = read_u64(&header, 16);
        let expires_at = read_u64(&header, 24);
        let payload_len = read_u32(&header, 32) as usize;
        let expected_digest: [u8; 32] = header[40..72].try_into().unwrap();
        if version != STDIN_VERSION
            || channel != CHANNEL_ABSTRACT_SOCKET
            || payload_len == 0
            || payload_len > MAX_PAYLOAD_SIZE
        {
            return Err("invalid session frame header over socket".to_string());
        }
        let now = now_epoch();
        if issued_at > now.saturating_add(30)
            || expires_at <= now
            || expires_at.saturating_sub(issued_at) > 120
        {
            return Err("session frame expired or outside its window".to_string());
        }
        let mut payload = Zeroizing::new(vec![0u8; payload_len]);
        recv_exact(fd, payload.as_mut_slice())?;
        let digest: [u8; 32] = Sha256::digest(payload.as_slice()).into();
        if digest != expected_digest {
            return Err("session frame payload digest mismatch".to_string());
        }
        let session = parse_session(payload.as_slice())?;
        Ok(ReceivedSession {
            session,
            updates: None,
            raw_payload: Some(payload),
        })
    })();
    unsafe { host_close(fd) };
    result
}

fn recv_exact(fd: i32, buffer: &mut [u8]) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < buffer.len() {
        let read =
            unsafe { host_recv(fd, buffer[offset..].as_mut_ptr().cast(), buffer.len() - offset, 0) };
        if read < 0 {
            return Err(format!(
                "recv session frame failed: {}",
                host_result_error(read as i64)
            ));
        }
        if read == 0 {
            return Err("credential socket closed before frame completed".to_string());
        }
        offset += read as usize;
    }
    Ok(())
}

// Linux syscall wrappers used inside Wine. The syscall numbers are stable on
// x86-64 Linux; calling them directly avoids depending on host libc linkage.
unsafe fn host_syscall3(number: i64, a1: i64, a2: i64, a3: i64) -> i64 {
    let result: i64;
    core::arch::asm!(
        "syscall",
        in("rax") number,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        lateout("rax") result,
        out("rcx") _,
        out("r11") _,
    );
    result
}

unsafe fn host_syscall6(
    number: i64,
    a1: i64,
    a2: i64,
    a3: i64,
    a4: i64,
    a5: i64,
    a6: i64,
) -> i64 {
    let result: i64;
    core::arch::asm!(
        "syscall",
        in("rax") number,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        in("r8") a5,
        in("r9") a6,
        lateout("rax") result,
        out("rcx") _,
        out("r11") _,
    );
    result
}

const HOST_SYS_SOCKET: i64 = 41;
const HOST_SYS_CONNECT: i64 = 42;
const HOST_SYS_ACCEPT: i64 = 43;
const HOST_SYS_SENDTO: i64 = 44;
const HOST_SYS_RECVFROM: i64 = 45;
const HOST_SYS_CLOSE: i64 = 3;

unsafe fn host_socket(domain: i32, kind: i32, protocol: i32) -> i32 {
    host_syscall3(HOST_SYS_SOCKET, domain as i64, kind as i64, protocol as i64) as i32
}

unsafe fn host_connect(fd: i32, address: *const core::ffi::c_void, length: u32) -> i32 {
    host_syscall3(HOST_SYS_CONNECT, fd as i64, address as i64, length as i64) as i32
}

unsafe fn host_send(fd: i32, buffer: *const core::ffi::c_void, length: usize, flags: i32) -> isize {
    host_syscall6(
        HOST_SYS_SENDTO,
        fd as i64,
        buffer as i64,
        length as i64,
        flags as i64,
        0,
        0,
    ) as isize
}

unsafe fn host_recv(fd: i32, buffer: *mut core::ffi::c_void, length: usize, flags: i32) -> isize {
    host_syscall6(
        HOST_SYS_RECVFROM,
        fd as i64,
        buffer as i64,
        length as i64,
        flags as i64,
        0,
        0,
    ) as isize
}

unsafe fn host_close(fd: i32) -> i32 {
    host_syscall3(HOST_SYS_CLOSE, fd as i64, 0, 0) as i32
}

/// Converts a negative raw Linux syscall return value into an io::Error.
/// Windows' last_os_error() would read GetLastError, which raw syscalls do
/// not set, so always carry the negated errno from the syscall result.
fn host_result_error(result: i64) -> std::io::Error {
    std::io::Error::from_raw_os_error((-result) as i32)
}

const HOST_SYS_READ: i64 = 0;
const HOST_SYS_POLL: i64 = 7;
const HOST_SYS_OPENAT: i64 = 257;

/// Opens a fresh read-only descriptor for this process's fd 2 through
/// procfs. The launcher's anonymous stderr pipe is attached to fd 2 (the
/// write end); reopening it O_RDONLY yields the read side of the same pipe.
fn open_proc_stderr_read_only() -> Result<i32, String> {
    const AT_FDCWD: i64 = -100;
    const O_RDONLY: i64 = 0;
    const O_CLOEXEC: i64 = 0o2000000;
    let path = b"/proc/self/fd/2\0";
    let fd: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") HOST_SYS_OPENAT,
            in("rdi") AT_FDCWD,
            in("rsi") path.as_ptr(),
            in("rdx") O_RDONLY | O_CLOEXEC,
            in("r10") 0_i64,
            lateout("rax") fd,
            out("rcx") _,
            out("r11") _,
        );
    }
    if fd < 0 {
        return Err(format!(
            "open /proc/self/fd/2 failed: {}",
            std::io::Error::from_raw_os_error((-fd) as i32)
        ));
    }
    Ok(fd as i32)
}

unsafe fn host_read(fd: i32, buffer: *mut core::ffi::c_void, length: usize) -> isize {
    host_syscall3(HOST_SYS_READ, fd as i64, buffer as i64, length as i64) as isize
}

/// Waits until `fd` is readable or `timeout_ms` elapses. Returns the poll
/// syscall result (negative values carry the negated errno).
unsafe fn host_poll_readable(fd: i32, timeout_ms: i32) -> i64 {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    let mut entry = PollFd {
        fd,
        events: 0x001, // POLLIN
        revents: 0,
    };
    host_syscall3(
        HOST_SYS_POLL,
        (&mut entry as *mut PollFd) as i64,
        1,
        timeout_ms as i64,
    )
}

#[cfg(target_arch = "x86_64")]
fn disable_wine_dumpable() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }
    let ntdll = wide("ntdll.dll");
    let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if module.is_null() {
        return;
    }
    let probe = unsafe { GetProcAddress(module, b"wine_get_version\0".as_ptr()) };
    if probe.is_null() {
        return;
    }
    // Inside Wine the Windows process is a native Linux x86-64 process. Make
    // it non-dumpable before opening /proc/self/fd/2 so unrelated local
    // processes cannot reopen this process's pipe descriptors.
    let _: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") 157_i64, // SYS_prctl on x86-64 Linux
            in("rdi") 4_i64,   // PR_SET_DUMPABLE
            in("rsi") 0_i64,
            in("rdx") 0_i64,
            in("r10") 0_i64,
            in("r8") 0_i64,
            lateout("rax") _,
            out("rcx") _,
            out("r11") _,
        );
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn disable_wine_dumpable() {}

#[cfg(windows)]
fn open_stderr_credential_pipe() -> Result<PipeHandle, String> {
    disable_wine_dumpable();
    // UMU/Proton runs inside a Steam Runtime container that replaces the
    // game's stdin with /dev/null and redirects stdout. The launcher's
    // anonymous stderr pipe survives container setup; reopen its write end
    // read-only inside this Wine process through the process-local proc fs.
    // The launcher pre-fills the intro frame into the game's stdin pipe (the
    // Steam Runtime container does not redirect stdin), so read it through
    // the standard input handle.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle as isize == -1 {
        return Err("credential stderr pipe is unavailable".to_string());
    }
    let kind = unsafe { GetFileType(handle) };
    if kind != 3 {
        unsafe {
            CloseHandle(handle);
        }
        return Err(format!(
            "refusing credential transport on non-pipe stderr handle type {kind}"
        ));
    }
    Ok(unsafe { PipeHandle::from_raw_handle(handle) })
}

#[cfg(not(windows))]
fn open_stderr_credential_pipe() -> Result<PipeHandle, String> {
    Err("credential stderr pipe is unavailable on this platform".to_string())
}

#[cfg(windows)]
fn verify_stdin_pipe() -> Result<*mut c_void, String> {
    const FILE_TYPE_PIPE: u32 = 3;
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle as isize == -1 {
        return Err("credential stdin handle is unavailable".to_string());
    }
    let kind = unsafe { GetFileType(handle) };
    if kind == FILE_TYPE_PIPE {
        return Ok(handle);
    }
    let mut mode = 0u32;
    if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
        return Err("refusing to read credentials from a console handle".to_string());
    }
    Err(format!(
        "refusing credential transport on non-pipe stdin handle type {kind}"
    ))
}

#[cfg(not(windows))]
fn verify_stdin_pipe() -> Result<*mut c_void, String> {
    Ok(ptr::null_mut())
}

fn read_stdin_exact(_handle: *mut c_void, output: &mut [u8]) -> Result<(), String> {
    use std::io::Read as _;
    let deadline = now_epoch().saturating_add(STDIN_READ_DEADLINE_SECONDS);
    let mut offset = 0usize;
    let mut stdin = std::io::stdin();
    while offset < output.len() {
        if now_epoch() > deadline {
            return Err("timed out waiting for credential stdin frame".to_string());
        }
        match stdin.read(&mut output[offset..]) {
            Ok(0) => return Err("stdin closed before credential frame completed".to_string()),
            Ok(read) => offset += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read credential stdin failed: {error}")),
        }
    }
    Ok(())
}

fn read_pipe_file_exact(file: &mut std::fs::File, output: &mut [u8]) -> Result<(), String> {
    use std::io::Read as _;
    let deadline = now_epoch().saturating_add(STDIN_READ_DEADLINE_SECONDS);
    let mut offset = 0usize;
    while offset < output.len() {
        if now_epoch() > deadline {
            return Err("timed out waiting for credential pipe frame".to_string());
        }
        match file.read(&mut output[offset..]) {
            Ok(0) => return Err("credential pipe closed before frame completed".to_string()),
            Ok(read) => offset += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read credential pipe failed: {error}")),
        }
    }
    Ok(())
}

fn parse_pipe_frame(file: &mut std::fs::File) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut header = [0u8; STDIN_HEADER_SIZE];
    read_pipe_file_exact(file, &mut header)?;
    if &header[..8] != STDIN_MAGIC {
        return Err("invalid credential pipe frame magic".to_string());
    }
    let version = read_u32(&header, 8);
    let channel = read_u32(&header, 12);
    let issued_at = read_u64(&header, 16);
    let expires_at = read_u64(&header, 24);
    let payload_len = read_u32(&header, 32) as usize;
    let expected_digest: [u8; 32] = header[40..72].try_into().unwrap();
    if version != STDIN_VERSION
        || channel != STDIN_CHANNEL_PIPE
        || payload_len == 0
        || payload_len > MAX_PAYLOAD_SIZE
    {
        return Err("invalid credential pipe frame header".to_string());
    }
    let now = now_epoch();
    if issued_at > now.saturating_add(30)
        || expires_at <= now
        || expires_at.saturating_sub(issued_at) > 120
    {
        return Err("credential pipe frame expired or outside its window".to_string());
    }
    let mut payload = Zeroizing::new(vec![0u8; payload_len]);
    read_pipe_file_exact(file, payload.as_mut_slice())?;
    let digest: [u8; 32] = Sha256::digest(payload.as_slice()).into();
    if digest != expected_digest {
        return Err("credential pipe payload digest mismatch".to_string());
    }
    Ok(payload)
}

fn drain_pipe_forever(mut file: std::fs::File) {
    use std::io::Read as _;
    let _ = std::thread::Builder::new()
        .name("bloader-pipe-drain".into())
        .spawn(move || {
            let mut buffer = [0u8; 512];
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
}

pub(super) fn receive_session() -> Result<Option<ReceivedSession>, String> {
    if let Some(transport) = pipe_transport() {
        match transport {
            PipeTransport::Socket => {
                return Ok(Some(receive_session_over_socket()?));
            }
            PipeTransport::Stdin => {
                // Legacy direct-Wine transport used by development smoke tests.
                let handle = verify_stdin_pipe()?;
                let mut header = [0u8; STDIN_HEADER_SIZE];
                read_stdin_exact(handle, &mut header)?;
                if &header[..8] != STDIN_MAGIC {
                    return Err("invalid credential stdin frame magic".to_string());
                }
                let version = read_u32(&header, 8);
                let channel = read_u32(&header, 12);
                let issued_at = read_u64(&header, 16);
                let expires_at = read_u64(&header, 24);
                let payload_len = read_u32(&header, 32) as usize;
                let expected_digest: [u8; 32] = header[40..72].try_into().unwrap();
                if version != STDIN_VERSION
                    || channel != STDIN_CHANNEL_PIPE
                    || payload_len == 0
                    || payload_len > MAX_PAYLOAD_SIZE
                {
                    return Err("invalid credential stdin frame header".to_string());
                }
                let now = now_epoch();
                if issued_at > now.saturating_add(30)
                    || expires_at <= now
                    || expires_at.saturating_sub(issued_at) > 120
                {
                    return Err("credential stdin frame expired or outside its window".to_string());
                }
                let mut payload = Zeroizing::new(vec![0u8; payload_len]);
                read_stdin_exact(handle, payload.as_mut_slice())?;
                let digest: [u8; 32] = Sha256::digest(payload.as_slice()).into();
                if digest != expected_digest {
                    return Err("credential stdin payload digest mismatch".to_string());
                }
                let session = parse_session(payload.as_slice())?;
                return Ok(Some(ReceivedSession {
                    session,
                    updates: None,
                    raw_payload: Some(payload),
                }));
            }
            PipeTransport::Stderr => {
                let pipe = open_stderr_credential_pipe()?;
                let mut file = std::fs::File::from(pipe);
                // Retain the validated payload for the in-process runtime handoff.
                let payload = parse_pipe_frame(&mut file)?;
                let session = parse_session(payload.as_slice())?;
                // The same anonymous pipe receives runner/game stderr output;
                // keep draining it so the launched process tree can never block
                // on a full pipe after credentials have been consumed.
                let drain = match file.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => std::fs::File::from(
                        open_stderr_credential_pipe()
                            .map_err(|error| format!("reopen credential drain pipe failed: {error}"))?,
                    ),
                };
                drain_pipe_forever(drain);
                drop(file);
                return Ok(Some(ReceivedSession {
                    session,
                    updates: None,
                    raw_payload: Some(payload),
                }));
            }
        }
    }
    let current_pid = unsafe { GetCurrentProcessId() };
    let pipe_name = wide(&format!(r"\\.\pipe\BMCBL.XUser.{current_pid}"));
    let handle = unsafe {
        CreateFileW(
            pipe_name.as_ptr(),
            GENERIC_READ,
            0,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    let Some(pipe) = OwnedHandle::new(handle) else {
        return Ok(None);
    };

    let mut server_pid = 0u32;
    if unsafe { GetNamedPipeServerProcessId(pipe.0, &mut server_pid) } == 0 {
        return Err("unable to identify BMCBL pipe server PID".to_string());
    }
    let parent_pid = parent_process_id(current_pid)
        .ok_or_else(|| "unable to identify Minecraft parent PID".to_string())?;
    if server_pid != parent_pid {
        return Err("pipe server is not the Minecraft parent process".to_string());
    }

    // Transfer the verified handle exactly once to the background reader.
    let updates = Updates {
        pipe: unsafe { PipeHandle::from_raw_handle(pipe.0) },
        server_pid,
    };
    mem::forget(pipe);
    let (session, mut payload) = updates.read()?;
    payload.zeroize();
    Ok(Some(ReceivedSession {
        session,
        updates: Some(updates),
        raw_payload: None,
    }))
}

fn read_frame(pipe: *mut c_void, server_pid: u32) -> Result<Vec<u8>, String> {
    let current_pid = unsafe { GetCurrentProcessId() };
    let mut header = [0u8; PIPE_HEADER_SIZE];
    read_exact(pipe, &mut header)?;
    if &header[..8] != PIPE_MAGIC {
        return Err("invalid XUser pipe magic".to_string());
    }

    let version = read_u32(&header, 8);
    let target_pid = read_u32(&header, 12);
    let launcher_pid = read_u32(&header, 16);
    let issued_at = read_u64(&header, 24);
    let expires_at = read_u64(&header, 32);
    let payload_len = read_u32(&header, 40) as usize;
    let expected_digest: [u8; 32] = header[48..80].try_into().unwrap();

    if version != PIPE_VERSION
        || target_pid != current_pid
        || launcher_pid != server_pid
        || payload_len == 0
        || payload_len > MAX_PAYLOAD_SIZE
    {
        return Err("invalid XUser transport header".to_string());
    }

    let now = now_epoch();
    if issued_at > now.saturating_add(30)
        || expires_at <= now
        || expires_at.saturating_sub(issued_at) > 120
    {
        return Err("XUser transport window expired".to_string());
    }

    let mut payload = vec![0u8; payload_len];
    if let Err(error) = read_exact(pipe, &mut payload) {
        payload.zeroize();
        return Err(error);
    }
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    if digest != expected_digest {
        payload.zeroize();
        return Err("XUser payload digest mismatch".to_string());
    }
    Ok(payload)
}

fn parse_session(payload: &[u8]) -> Result<Session, String> {
    let document: WireDocument = serde_json::from_slice(payload)
        .map_err(|_| "pre-authentication payload is not valid JSON".to_string())?;

    let mut private_blob = STANDARD
        .decode(&document.ecc_private_blob_b64)
        .map_err(|_| "invalid P-256 private key encoding".to_string())?;
    let signing_key = SigningKey::import_private_blob(mem::take(&mut private_blob))?;
    private_blob.zeroize();

    let xuid = parse_nonzero_decimal(&document.xbl_xuid)
        .ok_or_else(|| "invalid XUID".to_string())?;
    let local_id = parse_nonzero_decimal(&document.xbl_uhs).unwrap_or(xuid);
    if document.xbl_gamertag.trim().is_empty() {
        return Err("empty gamertag".to_string());
    }

    let age_group = match document
        .xbl_age_group
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "child" => XUSER_AGE_GROUP_CHILD,
        "teen" | "teenager" => XUSER_AGE_GROUP_TEEN,
        "adult" => XUSER_AGE_GROUP_ADULT,
        _ => XUSER_AGE_GROUP_UNKNOWN,
    };
    let mut privileges = document
        .xbl_privileges
        .as_deref()
        .unwrap_or_default()
        .split(|character: char| character.is_ascii_whitespace() || character == ',')
        .filter_map(|value| value.parse::<u32>().ok())
        .collect::<Vec<_>>();
    privileges.sort_unstable();
    privileges.dedup();

    let mut tokens = vec![
        token(
            &document.xbl_token,
            &document.xbl_uhs,
            XBOX_LIVE_RP,
            &document.xbl_token_expiry_epoch,
        )?,
        token(
            &document.sisu_token,
            &document.sisu_uhs,
            checked_rp(document.sisu_rp.as_deref(), PLAYFAB_RP)?,
            &document.sisu_expiry_epoch,
        )?,
        token(
            &document.mp_token,
            &document.mp_uhs,
            checked_rp(document.mp_rp.as_deref(), MULTIPLAYER_RP)?,
            &document.mp_expiry_epoch,
        )?,
        token(
            &document.realms_token,
            &document.realms_uhs,
            checked_rp(document.realms_rp.as_deref(), REALMS_RP)?,
            &document.realms_expiry_epoch,
        )?,
    ];

    match (
        document.achievements_token.as_deref(),
        document.achievements_uhs.as_deref(),
        document.achievements_expiry_epoch.as_deref(),
    ) {
        (None, None, None) => {}
        (Some(value), Some(hash), Some(expiry)) => tokens.push(token(
            value,
            hash,
            ACHIEVEMENTS_RP,
            expiry,
        )?),
        _ => return Err("incomplete Xbox achievements token".to_string()),
    }

    match (
        document.lic_token.as_deref(),
        document.lic_uhs.as_deref(),
        document.lic_expiry_epoch.as_deref(),
    ) {
        (None, None, None) => {}
        (Some(value), Some(hash), Some(expiry)) => tokens.push(token(
            value,
            hash,
            checked_rp(document.lic_rp.as_deref(), LICENSING_RP)?,
            expiry,
        )?),
        _ => return Err("incomplete licensing token".to_string()),
    }

    let gamer_picture_png = match document
        .gamer_picture_b64
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(encoded) => {
            let bytes = STANDARD
                .decode(encoded)
                .map_err(|_| "invalid gamer picture encoding".to_string())?;
            if bytes.len() > MAX_GAMER_PICTURE_BYTES || !bytes.starts_with(&PNG_SIGNATURE) {
                return Err("invalid gamer picture payload".to_string());
            }
            Some(bytes)
        }
        None => None,
    };

    let modern_gamertag = document
        .xbl_modern_gamertag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let modern_gamertag_suffix = document
        .xbl_modern_gamertag_suffix
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let unique_modern_gamertag = document
        .xbl_unique_modern_gamertag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    Ok(Session {
        xuid,
        local_id: XUserLocalId { value: local_id },
        gamertag: document.xbl_gamertag.clone(),
        modern_gamertag,
        modern_gamertag_suffix,
        unique_modern_gamertag,
        age_group,
        privileges,
        tokens,
        signing_key,
        gamer_picture_png,
    })
}

fn token(
    value: &str,
    user_hash: &str,
    relying_party: &str,
    expiry: &str,
) -> Result<TokenRecord, String> {
    let expires_at = expiry
        .parse::<u64>()
        .map_err(|_| "invalid token expiry".to_string())?;
    if value.is_empty()
        || parse_nonzero_decimal(user_hash).is_none()
        || relying_party.is_empty()
        || expires_at <= now_epoch().saturating_add(MIN_TOKEN_REMAINING_SECONDS)
    {
        return Err("invalid or expired Xbox token".to_string());
    }
    Ok(TokenRecord {
        token: value.to_string(),
        user_hash: user_hash.to_string(),
        relying_party: relying_party.to_string(),
        expires_at,
    })
}

fn checked_rp<'a>(provided: Option<&'a str>, expected: &'a str) -> Result<&'a str, String> {
    match provided {
        Some(value) if value != expected => Err("unexpected Xbox relying party".to_string()),
        Some(value) => Ok(value),
        None => Ok(expected),
    }
}

fn parse_nonzero_decimal(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|value| *value != 0)
}

fn parent_process_id(current_pid: u32) -> Option<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    let snapshot = OwnedHandle::new(snapshot)?;
    let mut entry: ProcessEntry32W = unsafe { mem::zeroed() };
    entry.size = mem::size_of::<ProcessEntry32W>() as u32;
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return None;
    }
    loop {
        if entry.process_id == current_pid {
            return Some(entry.parent_process_id);
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            return None;
        }
    }
}

fn read_exact(handle: *mut c_void, output: &mut [u8]) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < output.len() {
        let mut read = 0u32;
        let remaining = (output.len() - offset).min(u32::MAX as usize) as u32;
        let ok = unsafe {
            ReadFile(
                handle,
                output[offset..].as_mut_ptr().cast(),
                remaining,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            return Err("pipe closed before the full XUser session was received".to_string());
        }
        offset += read as usize;
    }
    Ok(())
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(core::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_identifiers_are_strict() {
        assert_eq!(parse_nonzero_decimal("123"), Some(123));
        assert_eq!(parse_nonzero_decimal("0"), None);
        assert_eq!(parse_nonzero_decimal("12x"), None);
    }

    #[test]
    fn relying_parties_cannot_be_replaced() {
        assert!(checked_rp(Some(MULTIPLAYER_RP), MULTIPLAYER_RP).is_ok());
        assert!(checked_rp(Some(XBOX_LIVE_RP), MULTIPLAYER_RP).is_err());
    }
}
