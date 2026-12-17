use std::{env, path::Path, process::Stdio};

use anyhow::{Context, Result};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::unix::pipe,
    process::{Child, Command},
};

pub(super) struct Process {
    pub(super) child: Child,
    pub(super) input: Box<dyn AsyncWrite + Unpin + Send>,
    pub(super) output: Box<dyn AsyncRead + Unpin + Send>,
}

pub(super) fn spawn(command: &str, cwd: &Path, pty: bool) -> Result<Process> {
    let mut shell = Command::new("/bin/bash");
    shell
        .args(["--noprofile", "--norc", "-c", command])
        .current_dir(cwd)
        .env_clear()
        .env("TERM", if pty { "xterm-256color" } else { "dumb" });
    for key in [
        "HOME",
        "PATH",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "LANG",
        "LANGUAGE",
        "LC_ALL",
        "LC_CTYPE",
        "LC_MESSAGES",
        "LC_COLLATE",
        "LC_NUMERIC",
        "LC_TIME",
        "LC_MONETARY",
    ] {
        if let Some(value) = env::var_os(key) {
            shell.env(key, value);
        }
    }

    if pty {
        let (master, slave) = pty_process::open()?;
        master.resize(pty_process::Size::new(24, 80))?;
        // The PTY command calls setsid before acquiring its controlling terminal.
        let child = pty_process::Command::from(shell).spawn(slave)?;
        let (output, input) = master.into_split();
        #[cfg(target_os = "linux")]
        let output = PtyOutput(output);
        Ok(Process {
            child,
            input: Box::new(input),
            output: Box::new(output),
        })
    } else {
        // Both child descriptors write to one blocking pipe in syscall order.
        let (writer, output) = pipe::pipe()?;
        let writer = writer.into_blocking_fd()?;
        let mut child = shell
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .spawn()?;
        let input = child.stdin.take().context("missing shell stdin pipe")?;
        Ok(Process {
            child,
            input: Box::new(input),
            output: Box::new(output),
        })
    }
}

pub(super) fn terminate(child: &mut Child) -> Result<()> {
    // Only an unreaped child pins the group ID against reuse.
    let id = child.id().context("shell already reaped")?;
    let group = Pid::from_raw(id.try_into()?).context("invalid shell process group")?;
    kill_process_group(group, Signal::KILL)?;
    Ok(())
}

#[cfg(target_os = "linux")]
struct PtyOutput(pty_process::OwnedReadPty);

#[cfg(target_os = "linux")]
impl AsyncRead for PtyOutput {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::{pin::Pin, task::Poll};

        // Linux reports EIO on the master when the last slave closes.
        match Pin::new(&mut self.get_mut().0).poll_read(cx, buf) {
            Poll::Ready(Err(e))
                if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) =>
            {
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}
