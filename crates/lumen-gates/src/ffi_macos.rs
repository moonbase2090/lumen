//! Small macOS process-inspection wrappers used by the hardened-mode gates.
//!
//! The calls live here so the gate programs can remain safe Rust. G2 needs the
//! real uid of the target before it tries `task_for_pid`: a denial against a
//! different user's process says nothing about same-user key isolation.

use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

unsafe extern "C" {
    static mut mach_task_self_: libc::mach_port_t;

    fn task_for_pid(
        task: libc::mach_port_t,
        pid: libc::pid_t,
        target: *mut libc::mach_port_t,
    ) -> libc::kern_return_t;

    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

/// The real uid of this process.
#[must_use]
pub fn real_uid() -> libc::uid_t {
    // SAFETY: `getuid` takes no arguments and has no failure case.
    unsafe { libc::getuid() }
}

/// Return the real uid of a live process.
///
/// # Errors
///
/// Returns the error reported by `proc_pidinfo`, including when the pid no
/// longer names a process.
pub fn process_real_uid(pid: libc::pid_t) -> io::Result<libc::uid_t> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = i32::try_from(size_of::<libc::proc_bsdinfo>())
        .map_err(|_| io::Error::other("proc_bsdinfo size does not fit c_int"))?;
    // SAFETY: `info` points to writable storage of exactly `size` bytes. On a
    // full-size return the kernel initialized the whole `proc_bsdinfo` value.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the full-size return above means every field was initialized.
    Ok(unsafe { info.assume_init() }.pbi_ruid)
}

/// Return the executable path of a live process.
///
/// # Errors
///
/// Returns the error reported by `proc_pidpath`, including when the pid no
/// longer names a process or the caller cannot inspect it.
pub fn process_path(pid: libc::pid_t) -> io::Result<PathBuf> {
    let mut bytes = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let size = u32::try_from(bytes.len())
        .map_err(|_| io::Error::other("process path buffer does not fit u32"))?;
    // SAFETY: `bytes` is writable for the full buffer size and remains alive
    // for the call. `proc_pidpath` writes at most the supplied byte count.
    let read = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), size) };
    if read <= 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(
        usize::try_from(read).map_err(|_| io::Error::other("negative process path length"))?,
    );
    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// What happened when the gate tried to obtain a Mach task port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPort {
    /// The kernel refused the request with this return code.
    Denied(libc::kern_return_t),
    /// The request succeeded. The wrapper released the acquired send right.
    Acquired,
}

/// Try to obtain the Mach task port for `pid`.
#[must_use]
pub fn task_port(pid: libc::pid_t) -> TaskPort {
    // SAFETY: libSystem initializes this process's task send right before
    // user code runs. Reading the exported value does not mutate it.
    let own_task = unsafe { mach_task_self_ };
    let mut target = 0;
    // SAFETY: `target` is a valid output pointer and both task and pid are
    // plain kernel names. The return code tells us whether it was initialized.
    let code = unsafe { task_for_pid(own_task, pid, &raw mut target) };
    if code != libc::KERN_SUCCESS {
        return TaskPort::Denied(code);
    }
    // SAFETY: a successful `task_for_pid` initialized `target` with a send
    // right in `own_task`; this process owns that right and may deallocate it.
    let _ = unsafe { mach_port_deallocate(own_task, target) };
    TaskPort::Acquired
}
