//! On relaunch the private hook binary waits until the wrapper has registered its process
//! group. Only then may it exec the qualified Claude snapshot, retaining the same PID.
use super::build_snapshot::BuildSnapshot;
use super::session::{SERVER_RUN_ENV, Session};
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::PathBuf;
use std::process::Command;

pub(super) fn prepare(session: &Session, first: bool) -> Result<(Command, Option<UnixStream>)> {
    if first {
        let executable = BuildSnapshot::executable_in(session.directory())?;
        return Ok((session.command(&executable, &[])?, None));
    }
    let (parent, child) = UnixStream::pair()?;
    let mut command = session.command(&session.directory().join("claudectl-hook"), &[])?;
    command
        .args(["server", "resume-child"])
        .arg(child.as_raw_fd().to_string())
        .arg("--");
    // SAFETY: the closure owns the socket. Only its forked copy loses close-on-exec.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(child.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((command, Some(parent)))
}

pub(super) struct Launch {
    channel: UnixStream,
    granted: io::Result<()>,
}

/// Until registration, the new group contains only the waiting hook process.
pub(super) fn register(pid: u32, channel: Option<UnixStream>) -> Option<Launch> {
    crate::exec::signals::watch(pid);
    channel.map(|mut channel| {
        let granted = if crate::exec::signals::stop_request().is_none() {
            channel.write_all(b"G")
        } else {
            Ok(())
        };
        let closed = channel.shutdown(Shutdown::Write);
        Launch {
            channel,
            granted: granted.and(closed),
        }
    })
}

impl Launch {
    /// Check after child exit so a foreground job suspended during startup keeps normal
    /// job control. A failed exec reports its OS error over the close-on-exec socket.
    pub(super) fn verify(self, signalled: bool) -> Result<()> {
        let mut report = Vec::new();
        self.channel.take(6).read_to_end(&mut report)?;
        if signalled && report.is_empty() {
            return Ok(());
        }
        self.granted?;
        match report.as_slice() {
            b"R" => Ok(()),
            [b'R', a, b, c, d] => {
                Err(io::Error::from_raw_os_error(i32::from_ne_bytes([*a, *b, *c, *d])).into())
            }
            _ => bail!("replacement launcher exited before exec"),
        }
    }
}

pub(super) fn exec_child(fd: RawFd, args: Vec<OsString>) -> Result<()> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let run = PathBuf::from(std::env::var_os(SERVER_RUN_ENV).context("missing server run")?);
    ensure!(
        run.canonicalize()?.join("claudectl-hook") == executable && fd >= 3,
        "invalid replacement launcher"
    );
    // SAFETY: duplicate the inherited descriptor into an owned one and keep both out
    // of the Claude process. No caller-supplied executable path is accepted.
    let copy = unsafe {
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
            return Err(io::Error::last_os_error().into());
        }
        let copy = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
        if copy == -1 {
            return Err(io::Error::last_os_error().into());
        }
        OwnedFd::from_raw_fd(copy)
    };
    let mut channel = UnixStream::from(copy);
    let mut permit = [0];
    if channel.read(&mut permit)? == 0 {
        std::process::exit(128 + libc::SIGTERM);
    }
    ensure!(&permit == b"G", "invalid replacement launch permit");
    let snapshot = BuildSnapshot::executable_in(&run)?;
    channel.write_all(b"R")?;
    let error = Command::new(snapshot).args(args).exec();
    channel.write_all(&error.raw_os_error().unwrap_or(libc::EIO).to_ne_bytes())?;
    Err(error).context("could not exec the qualified Claude snapshot")
}
