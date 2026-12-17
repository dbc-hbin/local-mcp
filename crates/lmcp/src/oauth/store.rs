use super::{Command, Config, RIGHTS, SCOPE, Server, random};
use anyhow::{Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde_json::{Value, json};
use std::path::Path;

const PATH: &str = "../oauth.db";

fn connect() -> Result<Connection> {
    let db = Connection::open_with_flags(
        PATH,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
    Ok(db)
}

fn config(db: &Connection) -> Result<Option<Config>> {
    let row = db
        .query_row(
            "SELECT origin,listen,allow_http,generation FROM config",
            [],
            |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    row.map(|(origin, listen, allow_http, generation)| {
        Config::new(origin, listen.parse()?, allow_http, generation)
    })
    .transpose()
}

pub(super) fn load() -> Result<Option<Config>> {
    if !Path::new(PATH).try_exists()? {
        return Ok(None);
    }
    config(&connect()?)
}

// Check the listener generation and perform each claim/rotation under the same
// SQLite write reservation as CLI approval, revocation and reconfiguration.
pub(super) async fn run<T: Send + 'static>(
    server: Server,
    f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || {
        let mut db = connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let generation: String = tx.query_row("SELECT generation FROM config", [], |r| r.get(0))?;
        ensure!(
            generation == server.generation,
            "restart after OAuth configuration changes"
        );
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    })
    .await?
}

pub(super) fn prune(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "DELETE FROM grants WHERE expires<=unixepoch();
        DELETE FROM clients WHERE created<unixepoch()-86400 AND NOT EXISTS
            (SELECT 1 FROM grants WHERE client=clients.id);",
    )?;
    Ok(())
}

pub(super) fn manage(command: Command) -> Result<Value> {
    crate::daemon::private_file(PATH)?;
    let mut db = connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch("
    CREATE TABLE IF NOT EXISTS config(
        origin TEXT NOT NULL, listen TEXT NOT NULL, allow_http INTEGER NOT NULL, generation TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS clients(
        id TEXT PRIMARY KEY, name TEXT NOT NULL, redirects TEXT NOT NULL, refresh_allowed INTEGER NOT NULL,
        created INTEGER NOT NULL DEFAULT (unixepoch())
    );
    CREATE TABLE IF NOT EXISTS grants(
        id TEXT PRIMARY KEY, client TEXT NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
        redirect TEXT NOT NULL, challenge TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
        ticket TEXT UNIQUE, code TEXT UNIQUE, access TEXT UNIQUE, refresh TEXT UNIQUE,
        access_until INTEGER, expires INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS client_grants ON grants(client);
    CREATE TABLE IF NOT EXISTS spent(
        hash TEXT PRIMARY KEY, family TEXT NOT NULL REFERENCES grants(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS spent_family ON spent(family);")?;
    // A rejected first command must not leave an empty file that prevents startup.
    tx.commit()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    prune(&tx)?;
    let current = config(&tx)?;
    let result = match command {
        Command::Configure {
            origin,
            listen,
            allow_loopback_http,
        } => {
            let next = Config::new(origin, listen, allow_loopback_http, random())?;
            let mut revoked = 0;
            if current
                .as_ref()
                .is_none_or(|old| old.origin != next.origin || old.listen != next.listen)
            {
                if current.as_ref().is_none_or(|old| old.origin != next.origin) {
                    revoked = tx.execute("DELETE FROM clients", [])?;
                }
                tx.execute("DELETE FROM config", [])?;
                tx.execute(
                    "INSERT INTO config VALUES(?,?,?,?)",
                    params![
                        next.origin,
                        listen.to_string(),
                        allow_loopback_http,
                        next.generation
                    ],
                )?;
            }
            json!({"origin":next.origin,"listen":listen,"resource":next.resource,"revoked_clients":revoked,"restart_required":true})
        }
        Command::Disable => {
            let revoked = tx.execute("DELETE FROM clients", [])?;
            tx.execute("DELETE FROM config", [])?;
            json!({"enabled":false,"revoked_clients":revoked,"restart_required":true})
        }
        Command::List => {
            let clients=tx.prepare("SELECT id,name,redirects,refresh_allowed FROM clients ORDER BY created DESC")?
                .query_map([],|r|Ok(json!({"client_id":r.get::<_,String>(0)?,"unverified_name":r.get::<_,String>(1)?,
                "redirect_uris":serde_json::from_str::<Value>(&r.get::<_,String>(2)?).map_err(|_|rusqlite::Error::InvalidQuery)?,
                "refresh_allowed":r.get::<_,bool>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let requests=tx.prepare("SELECT id,client,redirect,status,expires FROM grants ORDER BY expires")?
                .query_map([],|r|Ok(json!({"id":r.get::<_,String>(0)?,"client_id":r.get::<_,String>(1)?,
                "redirect_uri":r.get::<_,String>(2)?,"status":r.get::<_,String>(3)?,"expires_at":r.get::<_,i64>(4)?,"scope":SCOPE})))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            json!({"enabled":current.is_some(),"configuration":current.map(|s|json!({"origin":s.origin,"listen":s.listen,"resource":s.resource})),
                "clients":clients,"requests":requests,"rights":RIGHTS,
                "warning":"Approve only an ID from your own browser after checking the exact trusted redirect. Client names are unverified."})
        }
        Command::Revoke { client_id } => {
            ensure!(
                tx.execute("DELETE FROM clients WHERE id=?", [&client_id])? == 1,
                "unknown client"
            );
            json!({"revoked":client_id})
        }
        Command::Approve { ref id } | Command::Reject { ref id } => {
            let status = if matches!(command, Command::Approve { .. }) {
                "approved"
            } else {
                "rejected"
            };
            ensure!(tx.execute("UPDATE grants SET status=? WHERE id=? AND status='pending' AND expires>unixepoch()",params![status,id])?==1,"no matching pending request");
            json!({"id":id,"status":status,"scope":SCOPE,"rights":RIGHTS})
        }
    };
    tx.commit()?;
    Ok(result)
}
