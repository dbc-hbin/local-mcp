use std::io::{self, IsTerminal, Write};

use anyhow::{Result, ensure};
use serde_json::Value;

use super::{credential, valid_id, valid_name};

// The window needs neither key references nor the per-tunnel operation history.
pub(super) fn connections() -> Result<Vec<lmcp_desktop::TunnelRow>> {
    let Some(db) = super::existing()? else {
        return Ok(Vec::new());
    };
    let live = super::supervisor_live()?;
    let mut query =
        db.prepare("SELECT name,tunnel_id,phase,revision FROM tunnels ORDER BY name")?;
    let rows = query.query_map([], |row| {
        let phase: Option<String> = row.get(2)?;
        Ok(lmcp_desktop::TunnelRow {
            name: row.get(0)?,
            id: row.get(1)?,
            state: super::connection_state(live, phase.as_deref()).to_owned(),
            revision: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn prompt(label: &str) -> Result<String> {
    eprint!("{label} ");
    io::stderr().flush()?;
    let mut line = String::new();
    ensure!(io::stdin().read_line(&mut line)? != 0, "setup cancelled");
    Ok(line.trim().to_owned())
}

pub(super) fn save(name: &str, id: &str, key: &[u8]) -> Result<Value> {
    valid_name(name)?;
    valid_id(id)?;
    credential::validate_key(key)?;
    credential::register(name.to_owned(), id, None, key)
}

pub(super) fn run(env: Option<String>) -> Result<Value> {
    ensure!(
        env.is_some() || io::stdin().is_terminal(),
        "use a terminal for hidden key input or pass --env VARIABLE"
    );
    eprintln!("OpenAI tunnel setup");
    let name = prompt("Local name:")?;
    valid_name(&name)?;
    let id = prompt("Tunnel ID (tunnel_...):")?;
    valid_id(&id)?;

    let key = if let Some(var) = &env {
        credential::environment_key(var)?
    } else {
        lmcp_desktop::prompt_runtime_key()?
    };
    credential::validate_key(&key)?;
    eprintln!("\nTunnel: {name} ({id})");
    if let Some(var) = &env {
        eprintln!("Key: environment variable {var}. Start the daemon with {var} set.");
    } else {
        eprintln!("Key: macOS Keychain");
    }
    let answer = prompt("Save and enable this tunnel? [y/N]")?;
    ensure!(
        answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"),
        "setup cancelled"
    );
    credential::register(name, &id, env, &key)
}
