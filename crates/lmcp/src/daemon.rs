use std::{
    fs::{self, File, TryLockError},
    io::{self, Write},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
    signal::unix::{SignalKind, signal},
    task::JoinSet,
    time::timeout,
};

use crate::{
    control::{self, PROBE, Request, SOCKET, Status},
    mcp,
    runtime::Engine,
};

const OWNER: &str = "daemon.lock";

pub fn private_file(name: &str) -> io::Result<File> {
    File::options()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(name)
}

pub async fn start(dir: &Path, restart: bool) -> Result<Status> {
    // The kernel releases the lock on exit, including after a crash. A stale
    // filesystem entry alone proves neither liveness nor permission to stop.
    match private_file(OWNER)?.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => {
            let current = control::connect().await?;
            if !restart {
                return current.status().await;
            }
            current.stop().await?;
        }
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }

    let mut child = Command::new(std::env::current_exe()?)
        .arg("serve")
        .arg("--data-dir")
        .arg(dir)
        .arg("--json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(private_file("daemon.log")?)
        .process_group(0)
        .spawn()?;
    let result = ready(&mut child, dir).await;
    if result.is_err() && child.try_wait()?.is_none() {
        child.kill().await?;
    }
    result
}

async fn ready(child: &mut tokio::process::Child, dir: &Path) -> Result<Status> {
    let output = child.stdout.take().context("missing daemon startup pipe")?;
    let mut reader = BufReader::new(output);
    let mut line = String::new();
    let bytes = timeout(Duration::from_secs(15), reader.read_line(&mut line))
        .await
        .context("daemon startup timed out")??;
    ensure!(
        bytes > 0,
        "daemon did not start; see {}/run/daemon.log",
        dir.display()
    );
    let ready: Status = serde_json::from_str(&line)?;
    let live = control::connect().await?.status().await?;
    ensure!(
        live.instance_id == ready.instance_id && Some(live.pid) == child.id(),
        "daemon changed during startup"
    );
    Ok(live)
}

struct Listener {
    socket: UnixListener,
    inode: u64,
}

impl Listener {
    fn bind() -> Result<Self> {
        match fs::symlink_metadata(SOCKET) {
            Ok(meta) => {
                ensure!(
                    meta.file_type().is_socket(),
                    "refusing to replace a non-socket at {SOCKET}"
                );
                fs::remove_file(SOCKET)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let socket = UnixListener::bind(SOCKET)?;
        Ok(Self {
            socket,
            inode: fs::symlink_metadata(SOCKET)?.ino(),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if fs::symlink_metadata(SOCKET)
            .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.inode)
            && let Err(e) = fs::remove_file(SOCKET)
        {
            eprintln!("lmcp: socket cleanup: {e}");
        }
    }
}

async fn handle(
    mut stream: UnixStream,
    status: Arc<Status>,
    engine: Engine,
) -> Result<Option<UnixStream>> {
    match timeout(PROBE, control::accept(&mut stream, &status)).await?? {
        Request::Status => Ok(None),
        Request::ReloadTunnels => {
            crate::tunnel::changed();
            Ok(None)
        }
        Request::Stop(_) => Ok(Some(stream)),
        Request::Jobs(query) => {
            let result = engine.jobs.query(query, None);
            control::job_reply(&mut stream, result).await?;
            Ok(None)
        }
        Request::Mcp => {
            let connection = format!("stdio:{}", uuid::Uuid::new_v4());
            mcp::serve(stream, engine, connection).await?;
            Ok(None)
        }
    }
}

pub async fn serve(dir: &Path, json: bool) -> Result<()> {
    let owner = private_file(OWNER)?;
    owner
        .try_lock()
        .context("cannot acquire daemon ownership")?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let listener = Listener::bind()?;
    let engine = Engine::new()?;
    crate::results::prune()?;
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    let http = crate::oauth::start(engine.clone(), rx.clone()).await?;
    let tunnels = tokio::spawn(crate::tunnel::supervise(engine.clone(), rx));
    let status = Arc::new(Status {
        instance_id: uuid::Uuid::new_v4().to_string(),
        pid: std::process::id(),
        data_dir: dir.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    });
    status.print(json)?;
    io::stdout().flush()?;
    let mut tasks = JoinSet::new();
    let stop = loop {
        tokio::select! {
            _ = interrupt.recv() => break None,
            _ = terminate.recv() => break None,
            result = listener.socket.accept() => {
                let (stream, _) = result?;
                tasks.spawn(handle(stream, status.clone(), engine.clone()));
            }
            Some(outcome) = tasks.join_next(), if !tasks.is_empty() => match outcome {
                Ok(Ok(Some(stream))) => break Some(stream),
                Ok(Ok(None)) => (),
                Ok(Err(e)) => eprintln!("lmcp: connection failed: {e:#}"),
                Err(e) => eprintln!("lmcp: connection worker: {e}"),
            }
        }
    };
    drop(listener);
    shutdown.send_replace(true);
    tasks.shutdown().await;
    timeout(PROBE, engine.jobs.shutdown())
        .await
        .context("process shutdown timed out")??;
    // A disconnected client's blocking worker may still be finalizing its receipt.
    // Never allow the next daemon to recover it while it can still write.
    engine.drain().await;
    engine.adapters.shutdown().await;
    timeout(PROBE, tunnels)
        .await
        .context("tunnel shutdown timed out")???;
    if let Some(http) = http {
        timeout(PROBE, http)
            .await
            .context("HTTP shutdown timed out")???;
    }
    drop(engine);
    drop(owner);
    if let Some(mut stream) = stop {
        timeout(PROBE, control::stopped(&mut stream, &status.instance_id)).await??;
    }
    Ok(())
}
