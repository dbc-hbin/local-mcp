use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{Tunnel, open, private_file, valid_name};

#[derive(clap::Subcommand)]
pub(crate) enum KeyCommand {
    /// Read the runtime key from piped stdin into macOS Keychain, or reference a daemon environment variable
    Add {
        name: String,
        #[arg(long, value_name = "VARIABLE")]
        env: Option<String>,
    },
    /// Replace one key and reconnect only tunnels using that reference
    Rotate {
        name: String,
        #[arg(long, value_name = "VARIABLE")]
        env: Option<String>,
    },
    /// Remove an unused reference and its associated Keychain item
    Remove { name: String },
    /// List references without resolving secrets
    List,
}

fn validate_env(var: &str) -> Result<()> {
    ensure!(
        (1..=128).contains(&var.len())
            && !var.as_bytes()[0].is_ascii_digit()
            && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "expected an environment variable name"
    );
    Ok(())
}

pub(super) fn validate_key(bytes: &[u8]) -> Result<()> {
    ensure!(
        (1..=4096).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_graphic),
        "invalid runtime key"
    );
    ensure!(
        !bytes.starts_with(b"sk-admin-"),
        "use a runtime key, never an admin key"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
mod store {
    use super::*;
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };
    use std::io::{IsTerminal, Read};

    fn service() -> Result<String> {
        let dir = std::fs::canonicalize("..")?;
        Ok(format!(
            "local-mcp.openai.{}",
            blake3::hash(dir.as_os_str().as_encoded_bytes())
        ))
    }

    pub(super) fn get(account: &str) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(get_generic_password(&service()?, account)?))
    }

    pub(super) fn put(account: &str) -> Result<()> {
        let stdin = std::io::stdin();
        ensure!(
            !stdin.is_terminal(),
            "pipe one runtime key into stdin; interactive echo is unsafe"
        );
        let mut bytes = Zeroizing::new(Vec::with_capacity(4099));
        stdin.lock().take(4099).read_to_end(&mut bytes)?;
        if bytes.ends_with(b"\n") {
            bytes.pop();
            if bytes.ends_with(b"\r") {
                bytes.pop();
            }
        }
        validate_key(&bytes)?;
        save(account, &bytes)
    }

    pub(super) fn save(account: &str, bytes: &[u8]) -> Result<()> {
        set_generic_password(&service()?, account, bytes)?;
        Ok(())
    }

    pub(super) fn delete(account: &str) -> Result<()> {
        match delete_generic_password(&service()?, account) {
            Err(e) if e.code() == -25300 => Ok(()), // errSecItemNotFound
            result => Ok(result?),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod store {
    use super::*;
    use anyhow::bail;
    const MESSAGE: &str = "macOS Keychain unavailable; use --env VARIABLE";
    pub(super) fn get(_: &str) -> Result<Zeroizing<Vec<u8>>> {
        bail!(MESSAGE)
    }
    pub(super) fn put(_: &str) -> Result<()> {
        bail!(MESSAGE)
    }
    pub(super) fn delete(_: &str) -> Result<()> {
        bail!(MESSAGE)
    }
}

pub(super) fn environment_key(var: &str) -> Result<Zeroizing<Vec<u8>>> {
    validate_env(var)?;
    Ok(Zeroizing::new(
        std::env::var_os(var)
            .context("missing runtime key in environment")?
            .into_encoded_bytes(),
    ))
}

pub(super) fn resolve(tunnel: &Tunnel) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = if let Some(var) = &tunnel.env {
        environment_key(var)?
    } else {
        ensure!(
            tunnel.port.is_none(),
            "Keychain credentials cannot be routed to test servers"
        );
        store::get(
            tunnel
                .account
                .as_deref()
                .context("missing Keychain reference")?,
        )?
    };
    validate_key(&bytes)?;
    if tunnel.port.is_some() {
        let suffix = bytes
            .strip_prefix(b"lmcp-test-")
            .context("test control plane requires a synthetic key")?;
        ensure!(
            !suffix.is_empty() && suffix.iter().all(u8::is_ascii_alphanumeric),
            "invalid synthetic key"
        );
    }
    Ok(bytes)
}

pub(crate) fn key(command: KeyCommand) -> Result<Value> {
    change(command, None, store::put)
}

#[cfg(target_os = "macos")]
pub(super) fn register(
    name: String,
    tunnel_id: &str,
    env: Option<String>,
    bytes: &[u8],
) -> Result<Value> {
    change(KeyCommand::Add { name, env }, Some(tunnel_id), |account| {
        store::save(account, bytes)
    })
}

fn change(
    command: KeyCommand,
    tunnel_id: Option<&str>,
    put: impl FnOnce(&str) -> Result<()>,
) -> Result<Value> {
    let mut db = open()?;
    let (name, env, action) = match command {
        KeyCommand::List => {
            let mut query = db.prepare("SELECT name,env FROM credentials ORDER BY name")?;
            let rows = query.query_map([],|row| {
                let var: Option<String> = row.get(1)?;
                Ok(json!({"name":row.get::<_,String>(0)?,"source":if var.is_some(){"environment"}else{"keychain"},"env":var}))
            })?;
            return Ok(Value::Array(rows.collect::<rusqlite::Result<_>>()?));
        }
        KeyCommand::Add { name, env } => (name, env, "added"),
        KeyCommand::Rotate { name, env } => (name, env, "rotated"),
        KeyCommand::Remove { name } => (name, None, "removed"),
    };
    valid_name(&name)?;
    if let Some(var) = &env {
        validate_env(var)?;
    }
    // Serialize key writers, not supervisor reads. Never wait for stdin or Keychain in a DB transaction.
    let guard = private_file("tunnel-key.lock")?;
    guard.lock()?;
    let previous: Option<Option<String>> = db
        .query_row(
            "SELECT account FROM credentials WHERE name=?1",
            [&name],
            |r| r.get(0),
        )
        .optional()?;
    if action == "added" {
        ensure!(previous.is_none(), "key already registered");
    } else {
        ensure!(previous.is_some(), "unknown key");
    }
    if let Some(id) = tunnel_id {
        let duplicate = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM tunnels WHERE name=?1 OR tunnel_id=?2)",
            params![name, id],
            |row| row.get::<_, bool>(0),
        )?;
        ensure!(!duplicate, "cannot register duplicate tunnel name or ID");
    }
    let account = if action != "removed" && env.is_none() {
        let id = Uuid::new_v4().to_string();
        put(&id)?;
        Some(id)
    } else {
        None
    };
    let result = (|| -> Result<()> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if action == "removed" {
            tx.execute("DELETE FROM credentials WHERE name=?1", [&name])
                .context("remove dependent tunnels first")?;
        } else {
            if account.is_some() {
                ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM tunnels WHERE credential=?1 AND test_port IS NOT NULL)",[&name],|r| r.get::<_,bool>(0))?,"test tunnels require environment credentials");
            }
            tx.execute("INSERT INTO credentials(name,env,account) VALUES(?1,?2,?3) ON CONFLICT(name) DO UPDATE SET env=excluded.env,account=excluded.account",params![name,env,account])?;
            if let Some(id) = tunnel_id {
                super::register(&tx, &name, id, &name, None)?;
            } else if action == "rotated" {
                tx.execute("UPDATE tunnels SET generation=generation+1,revision=lower(hex(randomblob(16))),attempt=NULL,phase=NULL,retry_at=NULL,checked=NULL WHERE credential=?1",[&name])?;
            }
        }
        tx.commit()?;
        Ok(())
    })();
    if let Err(error) = result {
        if let Some(id) = account {
            store::delete(&id).context("failed to remove uncommitted key")?;
        }
        return Err(error);
    }
    if let Some(id) = previous.flatten() {
        store::delete(&id)
            .context("reference updated but old Keychain item could not be removed")?;
    }
    if tunnel_id.is_some() {
        return Ok(json!({"name":name,"provider":"openai","registered":true,"key":name}));
    }
    Ok(json!({"name":name,"action":action,"env":env}))
}
