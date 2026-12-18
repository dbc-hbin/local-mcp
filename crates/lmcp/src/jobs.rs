//! Daemon-owned terminal sessions. A transport connection never owns a child.
mod output;
mod service;
mod transport;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    runtime::Handle,
    sync::Notify,
    time::timeout,
};

use crate::{
    delivery::{Batch, Destination, Event, Notice},
    workspace::Workspace,
};
use output::{Chunk, Output};
use transport::Process;

const MAX_LIVE: usize = 64;
const RETAINED: usize = 256;
const OBSERVE: Duration = Duration::from_millis(1000);

#[derive(Serialize, Deserialize)]
pub(crate) enum Query {
    List,
    Show(u64),
    Logs(u64),
    Cancel(u64),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bash {
    command: String,
    pty: Option<bool>,
    name: Option<String>,
    ready: Option<service::Ready>,
    workdir: Option<String>,
    timeout: Option<u64>,
    yield_time_ms: Option<u64>,
    #[serde(default)]
    background: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    id: u64,
    yield_time_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    path: String,
    content: String,
    #[serde(default)]
    eof: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    path: String,
}

fn duration(ms: Option<u64>) -> Result<Duration> {
    let d = ms.map(Duration::from_millis).unwrap_or(OBSERVE);
    ensure!(
        d <= Duration::from_secs(2),
        "yield_time_ms must be 0..2000; use tool.wait for running jobs"
    );
    Ok(d)
}

fn parse_id(id: &str) -> Result<u64> {
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()),
        "expected proc://<id>"
    );
    Ok(id.parse()?)
}

#[derive(Default)]
struct Registry {
    live: Vec<Arc<Job>>,
    finished: VecDeque<Arc<Job>>,
    closing: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Jobs {
    registry: Arc<Mutex<Registry>>,
    pub(crate) destination: Destination,
}

type Input = Box<dyn AsyncWrite + Send + Unpin>;
struct Job {
    id: u64,
    started: Instant,
    owner: Destination,
    name: Option<String>,
    cwd: PathBuf,
    pty: bool,
    state: Mutex<State>,
    changed: Condvar,
    consumer: Mutex<()>,
    input: tokio::sync::Mutex<Option<Input>>,
    cancel: Notify,
    retired: Notify,
}

#[derive(Default)]
struct State {
    output: Output,
    notice: Notice,
    ready: bool,
    end: Option<End>,
    stopping: bool,
}
struct End {
    exit_code: Option<i32>,
    signal: Option<i32>,
    reason: &'static str,
    error: Option<String>,
}

impl Job {
    fn authorized(&self, ws: &Workspace) -> bool {
        self.cwd
            .to_str()
            .is_some_and(|path| ws.resolve(path).is_ok())
    }

    fn summary(&self, state: &State) -> Value {
        let mut value = json!({"id":self.id,"pty":self.pty});
        if let Some(name) = &self.name {
            value["name"] = name.as_str().into();
            value["ready"] = (state.ready && !state.stopping && state.end.is_none()).into();
        }
        if let Some(end) = &state.end {
            value["status"] = end.reason.into();
            value["completed_session_id"] = self.id.into();
            value["exit_code"] = end.exit_code.into();
            if let Some(signal) = end.signal {
                value["signal"] = signal.into();
            }
            if let Some(err) = &end.error {
                value["error"] = err.as_str().into();
            }
        } else {
            value["session_id"] = self.id.into();
            value["status"] = if state.stopping {
                "stopping"
            } else {
                "running"
            }
            .into();
        }
        value
    }

    fn inspect(&self, logs: bool, cancel: bool) -> Value {
        let mut state = self.state.lock().unwrap();
        if cancel && state.end.is_none() && !state.stopping {
            state.stopping = true;
            self.cancel.notify_one();
        }
        let mut result = self.summary(&state);
        if logs {
            add_chunk(&mut result, state.output.snapshot());
        }
        result
    }

    fn completion(&self, state: &State) -> Value {
        let mut result = self.summary(state);
        add_chunk(&mut result, state.output.preview());
        result["path"] = format!("proc://{}", self.id).into();
        result
    }

    fn collect(&self, observe: Duration, deadline: Instant, owner: bool) -> Result<Value> {
        let _claim = self
            .consumer
            .try_lock()
            .map_err(|_| anyhow::anyhow!("job already has a collector"))?;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(Duration::from_millis(150));
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, observe.min(remaining), |s| {
                s.end.is_none() && (!s.ready || s.stopping)
            })
            .unwrap();
        drop(state);
        // Revalidate after the wait, before moving the unread cursor. Do not hold
        // a workspace lock while the child runs or while waiting for output.
        let ws = Workspace::shell(true, deadline)?;
        ensure!(self.authorized(&ws), "job workspace is no longer approved");
        let mut state = self.state.lock().unwrap();
        let mut result = self.summary(&state);
        let finished = state.end.is_some();
        if owner {
            if finished {
                state.notice.clear();
            } else {
                state.notice.publish();
            }
        }
        add_chunk(&mut result, state.output.collect(finished));
        Ok(result)
    }

    async fn write(&self, content: String, eof: bool, deadline: Instant) -> Result<Value> {
        ensure!(
            !eof || !self.pty,
            "send a terminal control character instead of eof for PTY input"
        );
        ensure!(content.len() <= 65536, "stdin input exceeds 64 KiB");
        let mut input = self
            .input
            .try_lock()
            .context("another input is in progress")?;
        let writer = input
            .as_mut()
            .context("stdin is closed; the command was not restarted")?;
        {
            let state = self.state.lock().unwrap();
            ensure!(
                state.end.is_none() && !state.stopping,
                "process is no longer running"
            );
        }
        let budget = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(1));
        timeout(budget, writer.write_all(content.as_bytes()))
            .await
            .context("stdin timed out; delivery may be partial, do not resend blindly")?
            .context("stdin write failed; delivery may be partial")?;
        if eof {
            *input = None;
        }
        let mut receipt = self.inspect(false, false);
        receipt["bytes_written"] = content.len().into();
        receipt["stdin_closed"] = eof.into();
        Ok(receipt)
    }
}

fn add_chunk(result: &mut Value, chunk: Chunk) {
    result["output"] = chunk.text.into();
    result["output_replayed"] = chunk.replayed.into();
    result["omitted_bytes"] = chunk.omitted.into();
}

impl Jobs {
    pub(crate) fn push_result(&self, id: u64) -> Option<Value> {
        let job = self.get(id).ok()?;
        let ws = Workspace::shell(false, Instant::now() + OBSERVE).ok()?;
        let state = job.state.lock().unwrap();
        (job.authorized(&ws) && state.notice.pending()).then(|| job.completion(&state))
    }

    pub(crate) fn completions(&self, before: Instant) -> (Vec<Value>, Batch) {
        let jobs: Vec<_> = self
            .registry
            .lock()
            .unwrap()
            .finished
            .iter()
            .filter(|j| {
                j.started < before
                    && self.destination.accepts(&j.owner)
                    && j.state.lock().unwrap().notice.pending()
            })
            .cloned()
            .collect();
        let mut batch = Batch::default();
        let mut items = Vec::new();
        if !jobs.is_empty()
            && let Ok(ws) = Workspace::shell(false, Instant::now() + OBSERVE)
        {
            for job in jobs {
                let state = job.state.lock().unwrap();
                if !job.authorized(&ws) || !batch.claim(&state.notice) {
                    continue;
                }
                items.push(job.completion(&state));
                if items.len() == 8 {
                    break;
                }
            }
        }
        (items, batch)
    }

    fn get(&self, id: u64) -> Result<Arc<Job>> {
        let registry = self.registry.lock().unwrap();
        registry
            .live
            .iter()
            .chain(&registry.finished)
            .find(|j| j.id == id)
            .cloned()
            .context("unknown or expired job; do not rerun commands just to recover output")
    }

    // CLI calls are authenticated by the same-user socket. MCP callers must
    // additionally hold a current workspace grant, including when reading logs.
    pub(crate) fn query(&self, query: Query, workspace: Option<&Workspace>) -> Result<Value> {
        let allowed = |j: &Job| workspace.is_none_or(|ws| j.authorized(ws));
        let id = match query {
            Query::List => {
                let jobs: Vec<_> = {
                    let r = self.registry.lock().unwrap();
                    r.live.iter().chain(&r.finished).cloned().collect()
                };
                return Ok(Value::Array(
                    jobs.iter()
                        .filter(|j| allowed(j))
                        .map(|j| j.inspect(false, false))
                        .collect(),
                ));
            }
            Query::Show(id) | Query::Logs(id) | Query::Cancel(id) => id,
        };
        let job = self.get(id)?;
        ensure!(allowed(&job), "job workspace is no longer approved");
        Ok(job.inspect(
            matches!(query, Query::Logs(_)),
            matches!(query, Query::Cancel(_)),
        ))
    }

    pub(crate) fn read(&self, args: Value, deadline: Instant) -> Result<Value> {
        let Read { path } = serde_json::from_value(args)?;
        let id = path
            .strip_prefix("proc://")
            .context("invalid process path")?;
        let query = if id.is_empty() {
            Query::List
        } else {
            Query::Logs(parse_id(id)?)
        };
        self.query(query, Some(&Workspace::shell(false, deadline)?))
    }

    pub(crate) fn write(&self, args: Value, deadline: Instant) -> Result<Value> {
        let Write { path, content, eof } = serde_json::from_value(args)?;
        let id = path
            .strip_prefix("proc://")
            .context("invalid process path")?;
        let ws = Workspace::shell(true, deadline)?;
        if let Some(id) = id.strip_suffix("/kill") {
            ensure!(
                content.is_empty() && !eof,
                "kill requires empty content without eof"
            );
            return self.query(Query::Cancel(parse_id(id)?), Some(&ws));
        }
        let job = self.get(parse_id(id)?)?;
        ensure!(job.authorized(&ws), "job workspace is no longer approved");
        Handle::current().block_on(job.write(content, eof, deadline))
    }

    pub(crate) fn wait(&self, args: Value, deadline: Instant) -> Result<Value> {
        let Wait { id, yield_time_ms } = serde_json::from_value(args)?;
        let ws = Workspace::shell(true, deadline)?;
        let job = self.get(id)?;
        ensure!(job.authorized(&ws), "job workspace is no longer approved");
        drop(ws);
        job.collect(
            duration(yield_time_ms)?,
            deadline,
            self.destination.accepts(&job.owner),
        )
    }

    pub(crate) fn bash(&self, args: Value, deadline: Instant) -> Result<Value> {
        let spec: Bash = serde_json::from_value(args)?;
        let observation = duration(spec.yield_time_ms)?;
        let named = spec.name.is_some();
        let pty = spec.pty.unwrap_or(named);
        let timeout_seconds = spec.timeout.unwrap_or(if named { 0 } else { 300 });
        ensure!(
            timeout_seconds <= 86400,
            "timeout is in seconds (0..86400, 0 disables)"
        );
        let raw = spec.command.trim_end();
        let suffix = raw
            .strip_suffix('&')
            .filter(|s| !s.ends_with(['&', '\\', '>', '|']));
        let command = suffix.unwrap_or(raw);
        ensure!(
            !command.trim().is_empty() && !command.contains('\0'),
            "expected a nonempty command without NUL"
        );
        if let Some(name) = &spec.name {
            ensure!(
                (1..=48).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "invalid service name; use 1..48 ASCII letters, digits, dots, underscores or hyphens"
            );
            ensure!(
                spec.timeout.is_none() && !spec.background && suffix.is_none(),
                "run a named service in the foreground without timeout, background or trailing &"
            );
        } else {
            ensure!(spec.ready.is_none(), "ready requires a service name");
        }
        let startup = spec.ready.map(service::Ready::prepare).transpose()?;
        let ws = Workspace::shell(true, deadline)?;
        let cwd = ws.workdir(spec.workdir.as_deref().unwrap_or("."))?;
        let immediate = spec.background || suffix.is_some() || observation.is_zero();
        let job = {
            let mut registry = self.registry.lock().unwrap();
            ensure!(!registry.closing, "daemon shutting down");
            ensure!(
                !named || !registry.live.iter().any(|j| j.name == spec.name),
                "service name already in use; inspect proc:// instead of restarting"
            );
            ensure!(
                registry.live.len() < MAX_LIVE,
                "64 active processes; wait for one to finish"
            );
            // Opaque, exactly representable in JS and unrelated to the OS PID.
            let id = loop {
                let n = (uuid::Uuid::new_v4().as_u128() & ((1 << 53) - 1)) as u64;
                if n != 0
                    && !registry
                        .live
                        .iter()
                        .chain(&registry.finished)
                        .any(|j| j.id == n)
                {
                    break n;
                }
            };
            ws.check()?;
            let Process {
                child,
                input,
                output,
            } = transport::spawn(command, &cwd, pty)?;
            let job = Arc::new(Job {
                id,
                started: Instant::now(),
                owner: self.destination.clone(),
                name: spec.name,
                cwd,
                pty,
                state: Mutex::new(State {
                    ready: named && startup.is_none(),
                    ..State::default()
                }),
                changed: Condvar::new(),
                consumer: Mutex::new(()),
                input: tokio::sync::Mutex::new(Some(input)),
                cancel: Notify::new(),
                retired: Notify::new(),
            });
            registry.live.push(job.clone());
            let receipt = immediate.then(|| {
                job.state.lock().unwrap().notice.publish();
                job.inspect(false, false)
            });
            tokio::spawn(self.clone().monitor(
                job.clone(),
                child,
                output,
                timeout_seconds,
                startup,
            ));
            if let Some(receipt) = receipt {
                return Ok(receipt);
            }
            job
        };
        drop(ws);
        job.collect(observation, deadline, true)
    }

    async fn monitor(
        self,
        job: Arc<Job>,
        mut child: tokio::process::Child,
        mut output: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        seconds: u64,
        startup: Option<(service::Probe, Option<service::Log>)>,
    ) {
        let mut starting = startup.is_some();
        let (probe, mut log) = match startup {
            Some((probe, log)) => (Some(probe), log),
            None => (None, None),
        };
        let readiness = async move {
            let probe = probe.unwrap();
            timeout(probe.timeout, probe.wait())
                .await
                .map_err(|_| "service readiness timed out")?
        };
        tokio::pin!(readiness);
        let drain = async {
            let mut buf = [0u8; 16384];
            loop {
                let n = output.read(&mut buf).await?;
                if n == 0 {
                    log.take();
                    return Ok::<_, std::io::Error>(());
                }
                job.state.lock().unwrap().output.push(&buf[..n]);
                if let Some(matcher) = log.take() {
                    log = matcher.observe(&buf[..n]).await?;
                }
            }
        };
        tokio::pin!(drain);
        let timer = tokio::time::sleep(Duration::from_secs(seconds));
        tokio::pin!(timer);
        let mut drained = false;
        let mut error = None;
        let mut readiness_error = None;
        let (result, reason) = loop {
            let why = tokio::select! {
                status=child.wait()=>{
                    if starting {
                        readiness_error = Some("service exited before readiness");
                        break (status,"readiness_failed");
                    }
                    break (status,"completed");
                }
                ()=job.cancel.notified()=>"cancelled",
                ()=&mut timer, if seconds!=0=>"timed_out",
                result=&mut readiness, if starting=>{
                    match result {
                        Ok(())=>{
                            starting = false;
                            job.state.lock().unwrap().ready = true;
                            job.changed.notify_all();
                            continue;
                        }
                        Err(message)=>{
                            readiness_error = Some(message);
                            job.state.lock().unwrap().stopping = true;
                            "readiness_failed"
                        }
                    }
                }
                result=&mut drain, if !drained=>{
                    drained=true;
                    match result {
                        Ok(())=>continue,
                        Err(e)=>{error=Some(e.to_string());"failed"}
                    }
                }
            };
            if let Err(e) = transport::terminate(&mut child) {
                error = Some(format!("group termination: {e}"));
                if let Err(e) = child.start_kill() {
                    error = Some(format!("process termination: {e}"));
                }
            }
            break (child.wait().await, why);
        };
        job.input.lock().await.take();
        // Keep the last bytes even if the exit signal won the select. Do not let
        // an independently detached descendant keep a completed shell slot alive.
        if !drained {
            match timeout(Duration::from_millis(500), &mut drain).await {
                Ok(Ok(())) => (),
                Ok(Err(e)) => error = Some(e.to_string()),
                Err(_) => {
                    error = Some(
                        "output stream still open after shell exit; output may be incomplete"
                            .into(),
                    )
                }
            }
        }
        let (exit_code, signal) = match result {
            Ok(status) => (status.code(), status.signal()),
            Err(e) => {
                error = Some(e.to_string());
                (None, None)
            }
        };
        let mut registry = self.registry.lock().unwrap();
        let mut state = job.state.lock().unwrap();
        state.end = Some(End {
            exit_code,
            signal,
            reason: if error.is_some() { "failed" } else { reason },
            error: error.or_else(|| readiness_error.map(String::from)),
        });
        registry.live.retain(|j| j.id != job.id);
        registry.finished.push_back(job.clone());
        if registry.finished.len() > RETAINED {
            registry.finished.pop_front();
        }
        if state.notice.pending() {
            job.owner.notify(Event::Job(job.id));
        }
        job.changed.notify_all();
        job.retired.notify_waiters();
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        let live = {
            let mut r = self.registry.lock().unwrap();
            r.closing = true;
            r.live.clone()
        };
        for job in &live {
            job.cancel.notify_one();
        }
        for job in &live {
            let retired = job.retired.notified();
            if job.state.lock().unwrap().end.is_none() {
                retired.await;
            }
        }
        Ok(())
    }
}
