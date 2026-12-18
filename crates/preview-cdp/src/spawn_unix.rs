//! Unix browser launch with the DevTools pipe on file descriptors 3 (commands in) and 4
//! (replies out), in its own process group.
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// A close-on-exec pipe: `(read, write)`.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid two-element array for pipe(2) to fill.
    cvt(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
    // SAFETY: pipe(2) just returned these two open descriptors and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&read, &write] {
        // SAFETY: `fd` is open and owned; F_SETFD only changes its descriptor flags.
        cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok((read, write))
}

/// A close-on-exec duplicate of `fd` numbered 5 or higher, so `dup2` onto 3 and 4 in the
/// child never collides with (or keeps close-on-exec on) a descriptor it is copying.
fn above_four(fd: OwnedFd) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is open; F_DUPFD_CLOEXEC returns a new descriptor we then own.
    let dup = cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) })?;
    // SAFETY: `dup` was just created by fcntl and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

/// Kills the browser's process group while it has not been reaped.
#[derive(Clone)]
pub(crate) struct Killer(Arc<Mutex<Option<libc::pid_t>>>);

impl Killer {
    pub(crate) fn kill(&self) -> io::Result<()> {
        let mut group = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pgid) = *group {
            // SAFETY: `pgid` is our unreaped child's own group (setpgid(0, 0) in the child).
            if let Err(e) = cvt(unsafe { libc::killpg(pgid, libc::SIGKILL) })
                && e.raw_os_error() != Some(libc::ESRCH)
            {
                return Err(e);
            }
            *group = None;
        }
        Ok(())
    }
}

pub(crate) struct Child {
    child: std::process::Child,
    group: Killer,
}

impl Child {
    pub(crate) fn killer(&self) -> Killer {
        self.group.clone()
    }

    /// Keep the PID reserved through the group kill, even when the leader already exited.
    pub(crate) fn kill_and_wait(&mut self) -> io::Result<()> {
        self.group.kill()?;
        self.child.wait().map(|_| ())
    }
}

/// Launches `program args…` with the DevTools pipe on fds 3/4 in a new process group. Returns
/// the child, the pipe the browser reads commands from and the pipe it writes replies to.
pub(crate) fn spawn(program: &Path, args: &[OsString]) -> io::Result<(Child, File, File)> {
    let (child_in, to_browser) = pipe()?;
    let (from_browser, child_out) = pipe()?;
    let child_in = above_four(child_in)?;
    let child_out = above_four(child_out)?;
    let (in_fd, out_fd) = (child_in.as_raw_fd(), child_out.as_raw_fd());

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the hook runs between fork and exec and calls only async-signal-safe dup2 and
    // setpgid on descriptors that are open (>= 5) in the forked child.
    unsafe {
        command.pre_exec(move || {
            cvt(libc::dup2(in_fd, 3))?;
            cvt(libc::dup2(out_fd, 4))?;
            cvt(libc::setpgid(0, 0))?;
            Ok(())
        });
    }
    let child = command.spawn()?;
    // The child holds its own copies now; ours close so EOF reaches the reader.
    drop((child_in, child_out));
    let pgid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    let child = Child {
        child,
        group: Killer(Arc::new(Mutex::new(Some(pgid)))),
    };
    Ok((child, File::from(to_browser), File::from(from_browser)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn group_is_killed_even_if_leader_exits_first() {
        let (mut child, _, mut output) = spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 30 & echo ready >&4; exit 0".into()],
        )
        .unwrap();
        let mut ready = [0; 6];
        output.read_exact(&mut ready).unwrap();
        let killer = child.killer();
        let pid = child.child.id() as libc::pid_t;
        // Wait for the shell to exit without reaping it. Its child still owns fd 4.
        let mut status = std::mem::MaybeUninit::uninit();
        // SAFETY: pid names the owned child and status points to writable storage.
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as _,
                    status.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        child.kill_and_wait().unwrap();
        assert!(killer.0.lock().unwrap().is_none());
        killer.kill().unwrap();
        let mut poll = libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll refers to a live pipe and is the only element.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 2000) }, 1);
        assert_eq!(output.read(&mut ready).unwrap(), 0);
    }
}
