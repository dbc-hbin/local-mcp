//! Local configuration and receipts. A revision identifies one requested configuration;
//! an attempt identifies one independent poller in the operation ledger.
mod credential;
#[cfg(target_os = "macos")]
mod setup;
mod worker;

use std::{collections::HashMap, fs::TryLockError, net::SocketAddrV4, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinSet, spawn_blocking},
};
use uuid::Uuid;

use crate::daemon::private_file;
pub(crate) use credential::{KeyCommand, key};

const DB: &str = "../tunnel.db";
const OWNER: &str = "tunnel.lock";

static RELOAD: tokio::sync::Notify = tokio::sync::Notify::const_new();
pub(crate) fn changed() {
    RELOAD.notify_one();
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Register a tunnel or manage existing connections with --gui
    #[cfg(target_os = "macos")]
    Setup {
        /// List, disconnect or add OpenAI tunnels in the macOS setup window
        #[arg(long, conflicts_with = "env")]
        gui: bool,
        /// Reference a variable set here and in the daemon instead of using macOS Keychain
        #[arg(long, value_name = "VARIABLE")]
        env: Option<String>,
    },
    /// Register an existing OpenAI tunnel and enable it on this daemon
    Add {
        #[arg(value_parser = ["openai"])]
        provider: String,
        name: String,
        #[arg(long)]
        tunnel_id: String,
        /// Key reference (defaults to the tunnel name)
        #[arg(long)]
        key: Option<String>,
        /// Offline test control plane. Requires a synthetic lmcp-test-... environment key
        #[arg(long, value_name = "127.0.0.1:PORT")]
        test_loopback: Option<SocketAddrV4>,
    },
    /// Inspect configured connections and latest local evidence
    List,
    /// Request a new generation without interrupting unrelated connections
    Restart { name: String },
    /// Stop forwarding and unregister locally; does not delete an OpenAI resource
    Remove { name: String },
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        (1..=96).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "invalid name; use 1..96 ASCII letters, digits, dots, underscores or hyphens"
    );
    Ok(())
}

fn valid_id(tunnel_id: &str) -> Result<()> {
    let id = tunnel_id
        .strip_prefix("tunnel_")
        .context("expected tunnel_ ID")?;
    let valid = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    };
    let suffix = if let Some((prefix, body)) = id.split_once('_') {
        ensure!(
            prefix.len() == 4 && valid(prefix),
            "invalid tunnel namespace"
        );
        body
    } else {
        id
    };
    ensure!(
        suffix.len() == 32 && valid(suffix),
        "expected a tunnel ID with 32 lowercase letters or digits"
    );
    Ok(())
}

fn register(
    db: &Connection,
    name: &str,
    tunnel_id: &str,
    key: &str,
    port: Option<u16>,
) -> Result<()> {
    let inserted = db.execute(
        "INSERT INTO tunnels(name,tunnel_id,credential,test_port,revision)
         SELECT ?1,?2,name,?4,?5 FROM credentials WHERE name=?3 AND (?4 IS NULL OR env IS NOT NULL)",
        params![name, tunnel_id, key, port, Uuid::new_v4().to_string()],
    ).context("cannot register duplicate tunnel name or ID")?;
    ensure!(
        inserted == 1,
        "register the key first; loopback requires an environment key"
    );
    Ok(())
}

fn connect() -> Result<Connection> {
    let db = Connection::open_with_flags(
        DB,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.execute_batch("PRAGMA foreign_keys=ON;")?;
    Ok(db)
}

fn open() -> Result<Connection> {
    private_file(DB)?;
    let db = connect()?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS credentials(
        name TEXT PRIMARY KEY NOT NULL, env TEXT, account TEXT, CHECK ((env IS NULL) != (account IS NULL))
    );
    CREATE TABLE IF NOT EXISTS tunnels(
        name TEXT PRIMARY KEY NOT NULL, tunnel_id TEXT NOT NULL UNIQUE,
        credential TEXT NOT NULL REFERENCES credentials(name), test_port INTEGER,
        revision TEXT NOT NULL UNIQUE, generation INTEGER NOT NULL DEFAULT 1,
        attempt TEXT, phase TEXT, retry_at INTEGER, checked INTEGER
    );")?;
    Ok(db)
}

// A first writer may have created the private file without finishing its schema.
// Opening a list should repair that state but not create an unused database.
fn existing() -> Result<Option<Connection>> {
    std::path::Path::new(DB)
        .try_exists()?
        .then(open)
        .transpose()
}

// CLI only: AppKit must present the setup window on the process main thread.
pub(crate) fn manage(command: Command) -> Result<Value> {
    match command {
        #[cfg(target_os = "macos")]
        Command::Setup { gui: true, .. } => {
            lmcp_desktop::tunnel_form(setup::connections, setup::save, |row| {
                remove(&connect()?, &row.name, Some(&row.revision))
            })
        }
        #[cfg(target_os = "macos")]
        Command::Setup { gui: false, env } => setup::run(env),
        Command::List => match existing()? {
            Some(db) => list(&db),
            None => Ok(json!([])),
        },
        Command::Add {
            provider,
            name,
            tunnel_id,
            key,
            test_loopback,
        } => {
            valid_name(&name)?;
            let key = key.unwrap_or_else(|| name.clone());
            valid_name(&key)?;
            valid_id(&tunnel_id)?;
            let port = if let Some(addr) = test_loopback {
                ensure!(
                    addr.port() != 0 && *addr.ip() == std::net::Ipv4Addr::LOCALHOST,
                    "expected 127.0.0.1:PORT"
                );
                Some(addr.port())
            } else {
                None
            };
            register(&open()?, &name, &tunnel_id, &key, port)?;
            Ok(json!({"name":name,"provider":provider,"registered":true,"key":key}))
        }
        Command::Restart { name } => {
            let db = open()?;
            ensure!(db.execute("UPDATE tunnels SET generation=generation+1,revision=?2,attempt=NULL,phase=NULL,retry_at=NULL,checked=NULL WHERE name=?1",params![name,Uuid::new_v4().to_string()])?==1,"unknown tunnel");
            Ok(json!({"name":name,"restart_requested":true}))
        }
        Command::Remove { name } => remove(&open()?, &name, None),
    }
}

fn remove(db: &Connection, name: &str, revision: Option<&str>) -> Result<Value> {
    // Never disconnect a replacement registered under the same name while
    // the confirmation dialog was open. A key may serve several tunnels.
    let removed = db.execute(
        "DELETE FROM tunnels WHERE name=?1 AND (?2 IS NULL OR revision=?2)",
        params![name, revision],
    )?;
    if revision.is_some() {
        ensure!(
            removed == 1,
            "Connection changed. Review the refreshed list."
        );
    } else {
        ensure!(removed == 1, "unknown tunnel");
    }
    Ok(json!({"name":name,"removed":true}))
}

pub(crate) fn supervisor_live() -> Result<bool> {
    let owner = private_file(OWNER)?;
    Ok(match owner.try_lock_shared() {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(e)) => return Err(e.into()),
    })
}

fn connection_state(live: bool, phase: Option<&str>) -> &str {
    if live {
        phase.unwrap_or("pending")
    } else {
        "stopped"
    }
}

fn list(db: &Connection) -> Result<Value> {
    let live = supervisor_live()?;
    let mut query = db.prepare("SELECT name,tunnel_id,credential,test_port,generation,attempt,phase,retry_at,checked FROM tunnels ORDER BY name")?;
    let mut rows = query.query([])?;
    let mut result = Vec::new();
    let ledger = if live {
        Some(Connection::open_with_flags(
            "../state.db",
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?)
    } else {
        None
    };
    let mut latest = ledger
        .as_ref()
        .map(|db| {
            db.prepare(
                "SELECT max(finished) FROM operations WHERE connection=?1
         AND status='completed' AND connection GLOB 'openai:*'",
            )
        })
        .transpose()?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let attempt: Option<String> = row.get(5)?;
        let phase: Option<String> = row.get(6)?;
        let state = connection_state(live, phase.as_deref());
        let success = match (&mut latest, &attempt) {
            (Some(query), Some(id)) => query.query_row([format!("openai:{name}:{id}")], |r| {
                r.get::<_, Option<i64>>(0)
            })?,
            _ => None,
        };
        result.push(json!({
            "provider":"openai", "name":name, "tunnel_id":row.get::<_,String>(1)?,
            "key":row.get::<_,String>(2)?, "test_port":row.get::<_,Option<u16>>(3)?,
            "generation":row.get::<_,i64>(4)?, "attempt":attempt, "state":state,
            "ready":state=="ready", "retry_at":row.get::<_,Option<i64>>(7)?.filter(|_|live),
            "checked":row.get::<_,Option<i64>>(8)?, "last_successful_call":success
        }));
    }
    Ok(Value::Array(result))
}

#[derive(Clone)]
struct Tunnel {
    name: String,
    id: String,
    revision: String,
    port: Option<u16>,
    env: Option<String>,
    account: Option<String>,
}

fn configured() -> Result<HashMap<String, Tunnel>> {
    if !std::path::Path::new(DB).try_exists()? {
        return Ok(HashMap::new());
    }
    let db = connect()?;
    let mut stmt = db.prepare("SELECT t.name,t.tunnel_id,t.revision,t.test_port,c.env,c.account FROM tunnels t JOIN credentials c ON c.name=t.credential")?;
    Ok(stmt
        .query_map([], |r| {
            let name: String = r.get(0)?;
            Ok((
                name.clone(),
                Tunnel {
                    name,
                    id: r.get(1)?,
                    revision: r.get(2)?,
                    port: r.get(3)?,
                    env: r.get(4)?,
                    account: r.get(5)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

pub(crate) async fn supervise(
    engine: crate::runtime::Engine,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let owner = spawn_blocking(|| -> Result<_> {
        let owner = private_file(OWNER)?;
        // daemon.lock already excludes a second daemon. Reset old evidence before
        // advertising this supervisor as live to concurrent list commands.
        if std::path::Path::new(DB).try_exists()? {
            open()?.execute(
                "UPDATE tunnels SET generation=generation+1,phase=NULL,attempt=NULL,checked=NULL,retry_at=NULL WHERE attempt IS NOT NULL",
                [],
            )?;
        }
        owner.lock()?;
        Ok(owner)
    })
    .await??;
    let mut workers = JoinSet::<(String, Result<()>)>::new();
    let mut running = HashMap::<String, (String, Option<oneshot::Sender<()>>)>::new();
    let (checks, requests) = mpsc::channel(64);
    let checker = tokio::spawn(worker::check_polls(requests));
    changed();
    let mut retry = false;
    while !*shutdown.borrow() {
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            Some(done) = workers.join_next() => {
                let (name,outcome) = done?;
                running.remove(&name);
                if outcome.is_err() {
                    eprintln!("lmcp: tunnel worker failed; reconciling");
                    retry=true;
                } else { changed(); }
            }
            _ = tokio::time::sleep(Duration::from_secs(2)), if retry => changed(),
            _ = RELOAD.notified() => {
                let mut targets = match spawn_blocking(configured).await? {
                    Ok(targets) => {retry=false;targets},
                    Err(_) => {
                        retry=true;
                        eprintln!("lmcp: tunnel configuration unavailable; stopping forwarders");
                        HashMap::new()
                    }
                };
                for (name, (revision, stop)) in &mut running {
                    // Replacements start only after the old worker has joined.
                    if targets.remove(name).is_none_or(|t| t.revision != *revision) {
                        stop.take();
                    }
                }
                for (name,target) in targets {
                    let (tx,rx) = oneshot::channel();
                    running.insert(name,(target.revision.clone(),Some(tx)));
                    let engine=engine.clone();
                    let checks=checks.clone();
                    workers.spawn(async move {
                        let result = worker::run(&target,engine,rx,checks).await;
                        (target.name,result)
                    });
                }
            }
        }
    }
    drop(running);
    while let Some(done) = workers.join_next().await {
        done?.1?;
    }
    drop(checks);
    checker.await??;
    drop(owner);
    Ok(())
}
