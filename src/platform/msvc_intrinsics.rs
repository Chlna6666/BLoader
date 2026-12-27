// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! Provide the MSVC `__movsb` intrinsic symbol expected by MinHook's C sources
//! when the crate is cross-linked with clang-cl/lld-link, where the Windows
//! SDK header declares the intrinsic without attaching a compiler builtin.

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".globl __movsb",
    "__movsb:",
    "push rdi",
    "push rsi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "rep movsb",
    "pop rsi",
    "pop rdi",
    "ret",
);
