//! OpenAI Secure MCP Tunnel: https://github.com/openai/tunnel-client/blob/main/docs/protocol.md
//! No local listening socket, subprocess or per-tunnel engine. Only a terminal
//! upload is retried: its frozen body never goes back through the tool router.
use super::{Tunnel, connect, credential};
use crate::{mcp::Inbox, runtime::Engine};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, HeaderValue, Request},
};
use reqwest::{Client, Response, StatusCode};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinSet, spawn_blocking},
    time::{Instant, sleep, timeout, timeout_at},
};
use tower::ServiceExt;
use uuid::Uuid;

const SHARD: &str = "x-tunnel-shard-token";
const MAX_POLL: usize = 16 << 20;
const WORKERS: usize = 4;
const ORIGIN: &str = "http://localhost";

#[derive(Deserialize)]
struct Batch {
    commands: Vec<Value>,
}
#[derive(Deserialize)]
struct Command {
    request_id: String,
    shard_token: String,
    command_type: String,
    channel: Option<String>,
    response_timeout: Option<Value>,
    #[serde(default)]
    headers: BTreeMap<String, Vec<String>>,
    jsonrpc: Option<Value>,
}

fn duration(s: &str) -> Option<Duration> {
    let i = s.find(|c: char| !c.is_ascii_digit())?;
    let n: u64 = s[..i].parse().ok()?;
    let multiplier = match &s[i..] {
        "ns" => 1,
        "us" => 1_000,
        "ms" => 1_000_000,
        "s" => 1_000_000_000,
        "m" => 60_000_000_000,
        "h" => 3_600_000_000_000,
        _ => return None,
    };
    let nanos = n.checked_mul(multiplier)?;
    (nanos <= i64::MAX as u64).then(|| Duration::from_nanos(nanos))
}

fn backoff(attempt: u32, response: Option<&Response>) -> Duration {
    let minimum = response
        .filter(|r| matches!(r.status().as_u16(), 429 | 503))
        .and_then(|r| r.headers().get("retry-after")?.to_str().ok())
        .and_then(|s| {
            s.parse().ok().map(Duration::from_secs).or_else(|| {
                httpdate::parse_http_date(s)
                    .ok()?
                    .duration_since(SystemTime::now())
                    .ok()
            })
        })
        .unwrap_or_default()
        .min(Duration::from_secs(120));
    let base = 250u64 << attempt.min(7);
    minimum + Duration::from_millis(base + rand::random_range(0..=base / 2))
}

fn hint(headers: &HeaderMap) -> Option<HeaderValue> {
    let mut values = headers.get_all(SHARD).iter();
    let value = values.next()?;
    (values.next().is_none()
        && !value.is_empty()
        && value.len() <= 4096
        && value
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_graphic() && *b != b','))
    .then(|| value.clone())
}

async fn batch(mut response: Response) -> Result<Vec<Value>> {
    if response.status() == StatusCode::NO_CONTENT {
        return Ok(vec![]);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_POLL,
            "poll response exceeds 16 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice::<Batch>(&bytes)?.commands)
}

fn client(secret: &[u8], id: &str) -> Result<Client> {
    let mut headers = HeaderMap::new();
    let mut auth = HeaderValue::from_bytes(&[b"Bearer ".as_slice(), secret].concat())?;
    auth.set_sensitive(true);
    headers.insert("authorization", auth);
    headers.insert(
        "x-tunnel-client-name",
        HeaderValue::from_static("local-mcp"),
    );
    headers.insert(
        "x-tunnel-client-version",
        HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    headers.insert("x-tunnel-client-instance-id", id.parse()?);
    headers.insert(
        "x-tunnel-mcp-server-info",
        HeaderValue::from_static(r#"{"version":1,"channels":[{"name":"main"}]}"#),
    );
    Ok(Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(35))
        .build()?)
}

async fn dispatch(router: Router, cmd: Command, inbox: Inbox) -> Result<Vec<u8>> {
    let mut reply = json!({"channel":"main","request_id":cmd.request_id});
    if cmd.command_type == "session_termination" {
        reply["resp_code"] = 204.into();
        reply["resp_type"] = "session_termination_response".into();
    } else {
        let rpc = cmd.jsonrpc.context("missing jsonrpc")?;
        let mut builder = Request::post("/mcp")
            .extension(inbox)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        // The gateway authenticates the tunnel. Never forward its credentials,
        // authority, origin or framing fields to a local transport.
        for (key, values) in cmd.headers {
            let key = key.to_ascii_lowercase();
            if matches!(key.as_str(), "last-event-id" | "x-request-id") || key.starts_with("mcp-") {
                for value in values {
                    builder = builder.header(&key, value);
                }
            }
        }
        let request = builder.body(Body::from(serde_json::to_vec(&rpc)?))?;
        let response = router
            .oneshot(request)
            .await
            .expect("infallible MCP router");
        let status = response.status();
        reply["resp_code"] = status.as_u16().into();
        let mut headers = json!({});
        for key in [
            "Content-Type",
            "Mcp-Session-Id",
            "Mcp-Protocol-Version",
            "Last-Event-ID",
            "Access-Control-Expose-Headers",
            "WWW-Authenticate",
            "X-Request-Id",
        ] {
            let values: Vec<_> = response
                .headers()
                .get_all(key)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
                .collect();
            if !values.is_empty() {
                headers[if key == "X-Request-Id" {
                    "X-Tunnel-Mcp-Request-Id"
                } else {
                    key
                }] = json!(values);
            }
        }
        reply["resp_headers"] = headers;
        if rpc.get("id").is_none() && rpc.get("method").is_some() {
            reply["resp_type"] = "notify_ack".into();
        } else {
            let data = to_bytes(response.into_body(), 100 << 20).await?;
            reply["resp_type"] = "jsonrpc_response".into();
            reply["resp_json"]=serde_json::from_slice(&data).unwrap_or_else(|_|json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32603,"message":"MCP request failed; check protocol headers and message size"}}));
        }
    }
    Ok(serde_json::to_vec(&reply)?)
}

async fn deliver(
    client: Client,
    url: String,
    router: Router,
    cmd: Command,
    inbox: Inbox,
) -> Result<Option<HeaderValue>> {
    let shard = HeaderValue::from_str(&cmd.shard_token)?;
    ensure!(
        !shard.is_empty() && !cmd.request_id.is_empty(),
        "missing tunnel correlation"
    );
    let body = axum::body::Bytes::from(dispatch(router, cmd, inbox.clone()).await?);
    for attempt in 0..5 {
        let result = client
            .post(&url)
            .header(SHARD, &shard)
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await;
        if let Ok(response) = &result {
            if response.status().is_success() {
                inbox.delivered();
                return Ok(hint(response.headers()));
            }
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            ensure!(
                matches!(response.status().as_u16(), 408 | 429 | 502 | 503 | 504),
                "response refused"
            );
        }
        if attempt < 4 {
            sleep(backoff(attempt, result.as_ref().ok())).await;
        }
    }
    anyhow::bail!("terminal response unavailable")
}

struct Attempt {
    revision: String,
    id: String,
}

pub(super) struct Check(Arc<Attempt>, oneshot::Sender<bool>);

// Snapshot only after receiving the batch: a long poll that finishes later must
// observe a later registration check. Never hold the snapshot across network I/O.
fn validate(db: &mut Connection, batch: &mut Vec<Check>) -> Result<()> {
    let tx = db.transaction()?;
    {
        let mut query =
            tx.prepare_cached("SELECT 1 FROM tunnels WHERE revision=?1 AND attempt=?2")?;
        for Check(attempt, reply) in batch.drain(..) {
            let current = query.exists(params![attempt.revision, attempt.id])?;
            let _ = reply.send(current);
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) async fn check_polls(mut requests: mpsc::Receiver<Check>) -> Result<()> {
    let mut reader = None;
    let mut batch = Vec::new();
    loop {
        let receive = requests.recv_many(&mut batch, 64);
        let count = if reader.is_some() {
            match timeout(Duration::from_secs(1), receive).await {
                Ok(n) => n,
                Err(_) => {
                    let idle = reader.take();
                    spawn_blocking(move || drop(idle)).await?;
                    continue;
                }
            }
        } else {
            receive.await
        };
        if count == 0 {
            return Ok(());
        }
        (reader, batch) = spawn_blocking(move || {
            let result = reader.map_or_else(connect, Ok).and_then(|mut db| {
                validate(&mut db, &mut batch)?;
                Ok(db)
            });
            // Dropping unanswered senders fails the affected workers closed;
            // their supervisor reconciles them against the current configuration.
            batch.clear();
            (result.ok(), batch)
        })
        .await?;
    }
}

impl Attempt {
    async fn current(self: &Arc<Self>, checks: &mpsc::Sender<Check>) -> Result<bool> {
        let (tx, rx) = oneshot::channel();
        checks
            .send(Check(self.clone(), tx))
            .await
            .context("tunnel checker stopped")?;
        Ok(rx.await?)
    }

    async fn publish(self: &Arc<Self>, phase: &'static str, retry: Option<u64>) -> Result<bool> {
        let attempt = self.clone();
        spawn_blocking(move || {
            Ok(connect()?.execute(
                "UPDATE tunnels SET phase=?1,attempt=?2,retry_at=unixepoch()+?3,checked=unixepoch(),
                 generation=generation+CASE WHEN ?1='starting' AND attempt IS NOT NULL THEN 1 ELSE 0 END
                WHERE revision=?4 AND (?1='starting' OR attempt=?2)",
                params![phase, attempt.id, retry, attempt.revision],
            )? == 1)
        }).await?
    }
}

enum PollEnd {
    Reconfigured,
    AuthorizationRequired,
}

async fn poll(
    tunnel: &Tunnel,
    engine: Engine,
    attempt: &Arc<Attempt>,
    checks: &mpsc::Sender<Check>,
    client: Client,
) -> Result<PollEnd> {
    let router = crate::mcp::http(
        engine,
        format!("openai:{}:{}", tunnel.name, attempt.id),
        ORIGIN,
    );
    let origin = tunnel.port.map_or_else(
        || "https://api.openai.com".to_owned(),
        |p| format!("http://127.0.0.1:{p}"),
    );
    let base = format!("{origin}/v1/tunnels/{}", tunnel.id);
    let mut workers = JoinSet::<Option<HeaderValue>>::new();
    let mut recent = VecDeque::<String>::new();
    let mut token = None;
    let mut retry = 0;
    let mut ready = false;
    loop {
        // Backpressure limits both the number of polled batches and the number
        // of outstanding responses. Never fan one command out across retries.
        while workers.len() >= WORKERS {
            if let Some(Ok(Some(next))) = workers.join_next().await {
                token = Some(next);
            }
        }
        while let Some(joined) = workers.try_join_next() {
            if let Some(next) = joined? {
                token = Some(next);
            }
        }
        let mut request = client.get(format!(
            "{base}/poll?limit={}&timeout_ms=15000",
            WORKERS - workers.len()
        ));
        if let Some(hint) = &token {
            request = request.header(SHARD, hint);
        }
        let response = request.send().await;
        let received = Instant::now();
        let result = match response {
            Ok(r) if matches!(r.status().as_u16(), 200 | 204) => {
                let update = hint(r.headers());
                match batch(r).await {
                    Ok(commands) => Ok((update, commands)),
                    Err(_) => Err(("invalid_poll", None)),
                }
            }
            Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
                return Ok(if attempt.publish("authorization_required", None).await? {
                    PollEnd::AuthorizationRequired
                } else {
                    PollEnd::Reconfigured
                });
            }
            Ok(r) => Err(("poll_refused", Some(r))),
            Err(_) => Err(("offline", None)),
        };
        let (update, commands) = match result {
            Ok(batch) => batch,
            Err((phase, response)) => {
                ready = false;
                let delay = backoff(retry, response.as_ref());
                let seconds = delay.as_millis().div_ceil(1000) as u64;
                if !attempt.publish(phase, Some(seconds)).await? {
                    return Ok(PollEnd::Reconfigured);
                }
                retry = retry.saturating_add(1);
                sleep(delay).await;
                continue;
            }
        };
        retry = 0;
        if let Some(next) = update {
            token = Some(next);
        }
        // A CLI can exit after committing but before notifying us. Check even
        // an empty poll before dispatching or starting another long poll.
        let current = if ready {
            attempt.current(checks).await?
        } else {
            attempt.publish("ready", None).await?
        };
        if !current {
            return Ok(PollEnd::Reconfigured);
        }
        ready = true;
        for raw in commands {
            let Ok(cmd) = serde_json::from_value::<Command>(raw) else {
                continue;
            };
            if cmd.channel.as_deref().is_some_and(|s| s != "main")
                || !matches!(cmd.command_type.as_str(), "jsonrpc" | "session_termination")
                || recent.contains(&cmd.request_id)
            {
                continue;
            }
            if workers.len() >= WORKERS
                && let Some(Ok(Some(next))) = workers.join_next().await
            {
                token = Some(next);
            }
            let deadline = cmd
                .response_timeout
                .as_ref()
                .and_then(Value::as_str)
                .and_then(duration)
                .map(|d| received + d);
            if deadline.is_some_and(|d| d <= Instant::now()) {
                continue;
            }
            if recent.len() >= 1024 {
                recent.pop_front();
            }
            recent.push_back(cmd.request_id.clone());
            let job = deliver(
                client.clone(),
                format!("{base}/response"),
                router.clone(),
                cmd,
                Inbox::tunnel(&tunnel.id),
            );
            workers.spawn(async move {
                let outcome = if let Some(end) = deadline {
                    match timeout_at(end, job).await {
                        Ok(res) => res,
                        Err(_) => return None,
                    }
                } else {
                    job.await
                };
                match outcome {
                    Ok(token) => token,
                    Err(_) => {
                        eprintln!("lmcp: tunnel response not delivered; command not repeated");
                        None
                    }
                }
            });
        }
    }
}

pub(super) async fn run(
    tunnel: &Tunnel,
    engine: Engine,
    mut stop: oneshot::Receiver<()>,
    checks: mpsc::Sender<Check>,
) -> Result<()> {
    let attempt = Arc::new(Attempt {
        revision: tunnel.revision.clone(),
        id: Uuid::new_v4().to_string(),
    });
    if !attempt.publish("starting", None).await? {
        return Ok(());
    }
    let source = tunnel.clone();
    let setup = async {
        let secret = spawn_blocking(move || credential::resolve(&source)).await??;
        client(&secret, &attempt.id)
    };
    let client = tokio::select! {biased; _=&mut stop=>return Ok(()),result=setup=>result};
    if let Ok(client) = client {
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = poll(tunnel, engine, &attempt, &checks, client) => {
                if matches!(result?, PollEnd::Reconfigured) {
                    return Ok(());
                }
            }
        }
    } else if !attempt.publish("credential_unavailable", None).await? {
        return Ok(());
    }
    // Failed authentication needs a key rotation or explicit restart, not a retry loop.
    let _ = stop.await;
    Ok(())
}
