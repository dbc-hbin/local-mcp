//! Local, same-user IPC. The control handshake finishes before the stream
//! becomes an MCP transport; a tool call cannot switch it back to control.
use std::{io, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

pub const SOCKET: &str = "control.sock";
pub const PROBE: Duration = Duration::from_secs(5);
// Only job replies can contain retained output. Keep the u16 handshake unchanged.
const MAX_JOB_REPLY: usize = 2 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub instance_id: String,
    pub pid: u32,
    pub data_dir: PathBuf,
    pub version: String,
}

impl Status {
    pub fn print(&self, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string(self)?);
        } else {
            println!(
                "Local MCP {} running (pid {})\ninstance_id  {}\ndata_dir     {}",
                self.version,
                self.pid,
                self.instance_id,
                self.data_dir.display()
            );
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Status,
    Stop(String),
    Mcp,
    ReloadTunnels,
    Jobs(crate::jobs::Query),
}

// Both ends verify OS credentials. The instance ID selects a process, not a user.
fn authenticate(stream: &UnixStream) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == rustix::process::geteuid().as_raw(),
        "different local user"
    );
    Ok(())
}

async fn send(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    stream.write_u16(bytes.len().try_into()?).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    let mut bytes = vec![0; usize::from(stream.read_u16().await?)];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub async fn accept(stream: &mut UnixStream, status: &Status) -> Result<Request> {
    authenticate(stream)?;
    send(stream, status).await?;
    let request = receive(stream).await?;
    if let Request::Stop(id) = &request {
        ensure!(*id == status.instance_id, "daemon instance mismatch");
    }
    Ok(request)
}

pub struct Connection {
    status: Status,
    stream: UnixStream,
}

pub async fn connect() -> Result<Connection> {
    timeout(PROBE, async {
        let mut stream = UnixStream::connect(SOCKET)
            .await
            .context("daemon unavailable; run lmcp start")?;
        authenticate(&stream)?;
        let status: Status = receive(&mut stream).await?;
        ensure!(
            status.data_dir.join("run") == std::env::current_dir()?,
            "daemon directory mismatch"
        );
        Ok(Connection { status, stream })
    })
    .await
    .context("daemon handshake timed out")?
}

impl Connection {
    pub async fn reload_tunnels(mut self) -> Result<()> {
        send(&mut self.stream, &Request::ReloadTunnels).await
    }

    pub async fn jobs(mut self, query: crate::jobs::Query) -> Result<Value> {
        timeout(PROBE, async {
            send(&mut self.stream, &Request::Jobs(query)).await?;
            let len = self.stream.read_u32().await? as usize;
            ensure!(len <= MAX_JOB_REPLY, "job reply exceeds 2 MiB");
            let mut bytes = vec![0; len];
            self.stream.read_exact(&mut bytes).await?;
            let reply: Result<Value, String> = serde_json::from_slice(&bytes)?;
            reply.map_err(anyhow::Error::msg)
        })
        .await
        .context("job request timed out")?
    }

    pub async fn status(mut self) -> Result<Status> {
        send(&mut self.stream, &Request::Status).await?;
        Ok(self.status)
    }

    pub async fn stop(mut self) -> Result<String> {
        let id = self.status.instance_id;
        timeout(PROBE, async {
            send(&mut self.stream, &Request::Stop(id.clone())).await?;
            let stopped: String = receive(&mut self.stream).await?;
            ensure!(stopped == id, "wrong stop receipt");
            Ok(stopped)
        })
        .await
        .context("daemon shutdown not confirmed")?
    }
}

pub async fn job_reply(stream: &mut UnixStream, result: Result<Value>) -> Result<()> {
    let bytes = serde_json::to_vec(&result.map_err(|err| format!("{err:#}")))?;
    ensure!(bytes.len() <= MAX_JOB_REPLY, "job reply exceeds 2 MiB");
    timeout(PROBE, async {
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await
    })
    .await
    .context("job reply timed out")??;
    Ok(())
}

pub async fn stopped(stream: &mut UnixStream, id: &str) -> Result<()> {
    send(stream, &id).await
}

pub async fn stdio() -> Result<()> {
    let mut stream = connect().await?.stream;
    send(&mut stream, &Request::Mcp).await?;
    let stream = stream.into_std()?;
    stream.set_nonblocking(false)?;
    let mut upstream = stream.try_clone()?;
    // A blocking stdin read must not keep the client alive after daemon shutdown.
    std::thread::Builder::new()
        .name("mcp-input".into())
        .spawn(move || {
            if let Err(error) = io::copy(&mut io::stdin().lock(), &mut upstream) {
                eprintln!("lmcp: stdin forwarding: {error}");
            }
            let _ = upstream.shutdown(std::net::Shutdown::Write);
        })?;
    io::copy(&mut &stream, &mut io::stdout().lock())?;
    Ok(())
}
