// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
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
pub(super) fn receive_session_over_socket() -> Result<ReceivedSession, String> {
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
