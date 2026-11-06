//! Phase 0.5 OS gate experiments.
//!
//! Each experiment is a small program that prints what the operating system
//! actually did, so a run on a clean machine is the evidence. Only the
//! `ffi_mem` and `ffi_cred` modules use `unsafe`: they wrap `mmap`, `mlock`,
//! `munlock`, `mincore`, `madvise` and `getrlimit` (G6) and the socket
//! credential calls (G1), which have no safe equivalent in the standard
//! library. G2 keeps its macOS process and Mach calls here; G9 and G10 keep
//! their Linux calls in named FFI modules beside their binaries. Every
//! `unsafe` block states why it is sound.

#![deny(unsafe_code)]

#[allow(
    unsafe_code,
    reason = "FFI wrappers for memory locking; see the module docs"
)]
#[cfg(unix)]
pub mod ffi_mem;

#[allow(
    unsafe_code,
    reason = "FFI wrappers for socket credentials; see the module docs"
)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod ffi_cred;

#[allow(
    unsafe_code,
    reason = "FFI wrappers for macOS process and Mach task inspection; see the module docs"
)]
#[cfg(target_os = "macos")]
pub mod ffi_macos;
