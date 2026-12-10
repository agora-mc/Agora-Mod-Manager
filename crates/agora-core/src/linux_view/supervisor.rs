//! A Linux tool's private subreaper, outside the tool's mount and user namespaces.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::libc as c;
use nix::unistd::{fork, pipe2, ForkResult};

use crate::event_sink::CancellationToken;

const POLL_MS: i32 = 25;

pub(crate) fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { c::syscall(c::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The callback and its raw descriptors are prepared in the parent. From fork until exec,
/// the callback and supervisor must only use async-signal-safe operations.
pub(super) fn run(
    cancel: Option<&CancellationToken>,
    timeout: Option<Duration>,
    worker_fds: &[RawFd],
    prefix_lock: Option<RawFd>,
    worker: impl FnOnce(),
) -> io::Result<(ExitStatus, u32)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok((ExitStatus::from_raw(c::SIGKILL), 0));
    }
    let owner = pidfd(std::process::id() as i32)?;
    let wake = unsafe { c::eventfd(0, c::EFD_CLOEXEC | c::EFD_NONBLOCK) };
    if wake < 0 {
        return Err(io::Error::last_os_error());
    }
    let wake = unsafe { OwnedFd::from_raw_fd(wake) };
    let (report, reply) = pipe2(OFlag::O_CLOEXEC).map_err(io::Error::from)?;
    let (owner_fd, wake_fd, reply_fd) = (owner.as_raw_fd(), wake.as_raw_fd(), reply.as_raw_fd());
    let mut keep = vec![owner_fd, wake_fd, reply_fd];
    keep.extend(worker_fds);
    keep.extend(prefix_lock);
    keep.sort_unstable();
    keep.dedup();
    match unsafe { fork() }.map_err(io::Error::from)? {
        ForkResult::Child => supervise(owner_fd, wake_fd, reply_fd, &keep, worker_fds, worker),
        ForkResult::Parent { child } => {
            drop(reply);
            let start = Instant::now();
            let mut timed_out = false;
            let mut stopping = false;
            loop {
                let mut status = 0;
                let waited = wait(child.as_raw(), &mut status);
                if waited < 0 {
                    return Err(io::Error::last_os_error());
                }
                if waited > 0 {
                    if status != 0 {
                        return Err(io::Error::other(format!(
                            "Could not supervise the tool (helper {}).",
                            ExitStatus::from_raw(status)
                        )));
                    }
                    break;
                }
                if !stopping {
                    timed_out = timeout.is_some_and(|timeout| start.elapsed() >= timeout);
                    if timed_out || cancel.is_some_and(CancellationToken::is_cancelled) {
                        let bytes = 1u64.to_ne_bytes();
                        if !super::linux_impl::write_raw(wake_fd, &bytes) {
                            return Err(io::Error::last_os_error());
                        }
                        stopping = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(POLL_MS as u64));
            }
            if timed_out {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for Proton",
                ));
            }
            let mut report = File::from(report);
            let mut status = [0; 4];
            let mut pid = [0; 4];
            report.read_exact(&mut status)?;
            report.read_exact(&mut pid)?;
            Ok((
                ExitStatus::from_raw(i32::from_ne_bytes(status)),
                u32::from_ne_bytes(pid),
            ))
        }
    }
}

fn supervise(
    owner: RawFd,
    wake: RawFd,
    reply: RawFd,
    keep: &[RawFd],
    worker_fds: &[RawFd],
    worker: impl FnOnce(),
) -> ! {
    // A terminal's Ctrl-C can kill Agora. The helper must survive long enough to empty its tree.
    if unsafe { c::setsid() } < 0
        || unsafe { c::prctl(c::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0
        || unsafe { c::signal(c::SIGCHLD, c::SIG_DFL) } == c::SIG_ERR
        || !close_unrelated_fds(keep)
    {
        unsafe { c::_exit(125) };
    }
    let children = unsafe {
        c::open(
            c"/proc/thread-self/children".as_ptr(),
            c::O_RDONLY | c::O_CLOEXEC,
        )
    };
    if children < 0 {
        unsafe { c::_exit(125) };
    }
    let mut stop = [
        c::pollfd {
            fd: owner,
            events: c::POLLIN,
            revents: 0,
        },
        c::pollfd {
            fd: wake,
            events: c::POLLIN,
            revents: 0,
        },
    ];
    let mut result = c::SIGKILL;
    let mut pid: c::pid_t = 0;
    if !should_stop(&mut stop, 0) {
        pid = unsafe { c::fork() };
        if pid < 0 {
            unsafe { c::_exit(125) };
        }
        if pid == 0 {
            for fd in [owner, wake, reply, children] {
                unsafe { c::close(fd) };
            }
            worker();
            unsafe { c::_exit(126) };
        }
        // Leave only the worker with these write ends. The parent can read its setup/exec
        // report after this supervisor has reaped the whole tree.
        for &fd in worker_fds {
            unsafe { c::close(fd) };
        }
        while wait(pid, &mut result) == 0 && !should_stop(&mut stop, POLL_MS) {}
        drain_tree(children);
    }
    let _ = super::linux_impl::write_raw(reply, &result.to_ne_bytes());
    let _ = super::linux_impl::write_raw(reply, &pid.to_ne_bytes());
    unsafe { c::_exit(0) }
}

fn close_unrelated_fds(keep: &[RawFd]) -> bool {
    let mut start = 3u32;
    for end in keep.iter().copied().map(|fd| fd as u32).chain([u32::MAX]) {
        if start < end {
            let last = if end == u32::MAX { end } else { end - 1 };
            if unsafe { c::syscall(c::SYS_close_range, start, last, 0u32) } != 0 {
                return false;
            }
        }
        start = start.max(end.saturating_add(1));
    }
    true
}

fn wait(pid: c::pid_t, status: &mut i32) -> c::pid_t {
    loop {
        let waited = unsafe { c::waitpid(pid, status, c::WNOHANG | c::__WALL) };
        if waited >= 0 || io::Error::last_os_error().raw_os_error() != Some(c::EINTR) {
            return waited;
        }
    }
}

fn should_stop(fds: &mut [c::pollfd; 2], timeout: i32) -> bool {
    loop {
        let ready = unsafe { c::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready >= 0 || io::Error::last_os_error().raw_os_error() != Some(c::EINTR) {
            return ready != 0;
        }
    }
}

fn drain_tree(children: RawFd) {
    let mut status = 0;
    let mut passes: u32 = 0;
    loop {
        match wait(-1, &mut status) {
            // This single-threaded subreaper is the only waiter, and ECHILD proves there is
            // nobody left to adopt. One /proc scan can miss children that exit during the read.
            -1 => return,
            0 => {
                // Wine flushes its registry on SIGTERM. Give it time to do so before SIGKILL.
                if passes >= 40 {
                    signal_children(children, c::SIGKILL);
                } else if passes.is_multiple_of(8) {
                    signal_children(children, c::SIGTERM);
                }
                passes = passes.saturating_add(1);
                unsafe { c::poll(std::ptr::null_mut(), 0, POLL_MS) };
            }
            _ => {}
        }
    }
}

fn signal_children(children: RawFd, signal: i32) {
    if unsafe { c::lseek(children, 0, c::SEEK_SET) } < 0 {
        return;
    }
    let mut buffer = [0u8; 512];
    let mut pid: Option<i32> = Some(0);
    loop {
        let count = unsafe { c::read(children, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(c::EINTR) {
                continue;
            }
            // A short read can split a PID. Only a separator or EOF completes it.
            return;
        }
        if count == 0 {
            break;
        }
        for byte in &buffer[..count as usize] {
            if byte.is_ascii_digit() {
                pid = pid.and_then(|value| {
                    value
                        .checked_mul(10)
                        .and_then(|value| value.checked_add(i32::from(*byte - b'0')))
                });
            } else {
                if let Some(value) = pid {
                    if value > 0 {
                        // A direct child keeps its PID until this process reaps it.
                        unsafe { c::kill(value, signal) };
                    }
                }
                pid = Some(0);
            }
        }
    }
    if let Some(value) = pid {
        if value > 0 {
            unsafe { c::kill(value, signal) };
        }
    }
}
