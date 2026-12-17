use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use rmcp::model::Tool;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::{Host, Url};

const DB: &str = "../external.db";

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Register a trusted program (absolute path, no inherited environment). Do not include secrets.
    AddStdio {
        name: String,
        /// Fixed working directory. Use a distinct registration per workspace.
        #[arg(long, default_value = "/")]
        cwd: PathBuf,
        program: PathBuf,
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Register a credential-free HTTPS endpoint (HTTP allowed on loopback only).
    AddHttp { name: String, url: String },
    /// Forget a registration and its cached catalog.
    Remove { name: String },
    /// Read registered servers and cached tool summaries without connecting.
    List,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Endpoint {
    Stdio {
        program: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
    },
    Http {
        url: String,
    },
}

impl Endpoint {
    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Self::Stdio { program, cwd, .. } => {
                ensure!(
                    program.is_absolute() && program.is_file(),
                    "expected absolute program path"
                );
                ensure!(
                    cwd.is_absolute() && cwd.is_dir() && cwd.canonicalize()? == *cwd,
                    "working directory unavailable or changed"
                );
            }
            Self::Http { url } => {
                let endpoint = Url::parse(url).context("invalid MCP URL")?;
                let local = match endpoint.host() {
                    Some(Host::Domain("localhost")) => true,
                    Some(Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(Host::Ipv6(ip)) => ip.is_loopback(),
                    _ => false,
                };
                ensure!(
                    endpoint.scheme() == "https" || (endpoint.scheme() == "http" && local),
                    "use HTTPS or loopback HTTP"
                );
                ensure!(
                    endpoint.username().is_empty()
                        && endpoint.password().is_none()
                        && endpoint.query().is_none()
                        && endpoint.fragment().is_none(),
                    "credentials, query strings and fragments are not allowed"
                );
            }
        }
        Ok(())
    }
}

pub(crate) async fn manage(command: Command) -> Result<Value> {
    tokio::task::spawn_blocking(move || {
        let (name, endpoint) = match command {
            Command::List => return Ok(summaries(load(None)?, "")),
            Command::Remove { name } => {
                ensure!(
                    std::path::Path::new(DB).try_exists()?
                        && Connection::open_with_flags(DB, OpenFlags::SQLITE_OPEN_READ_WRITE)?
                            .execute("DELETE FROM servers WHERE name=?", [&name])?
                            == 1,
                    "unknown MCP server"
                );
                return Ok(json!({"removed": name}));
            }
            Command::AddStdio {
                name,
                cwd,
                program,
                args,
            } => {
                ensure!(cwd.is_absolute(), "expected absolute working directory");
                (
                    name,
                    Endpoint::Stdio {
                        program,
                        args,
                        cwd: cwd.canonicalize()?,
                    },
                )
            }
            Command::AddHttp { name, url } => (name, Endpoint::Http { url }),
        };
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
            "expected 1-64 ASCII letters, digits, underscores or hyphens"
        );
        ensure!(
            !matches!(
                name.as_str(),
                "list"
                    | "search"
                    | "describe"
                    | "refresh"
                    | "call"
                    | "then"
                    | "__proto__"
                    | "constructor"
                    | "prototype"
            ),
            "reserved MCP name"
        );
        endpoint.validate()?;
        let db = Connection::open(DB)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS servers (
            generation INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE NOT NULL,
            endpoint TEXT NOT NULL, tools TEXT
        )",
        )?;
        ensure!(
            db.execute(
                "INSERT INTO servers (name, endpoint) VALUES (?, ?) ON CONFLICT(name) DO NOTHING",
                params![name, serde_json::to_string(&endpoint)?]
            )? == 1,
            "MCP name already registered; remove it first"
        );
        Ok(json!({"added": name}))
    })
    .await?
}

pub(super) struct Server {
    pub name: String,
    pub generation: i64,
    pub endpoint: Endpoint,
    pub tools: Option<Vec<Tool>>,
}

pub(super) fn load(name: Option<&str>) -> Result<Vec<Server>> {
    if !std::path::Path::new(DB).try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(DB, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = db.prepare("SELECT name, generation, endpoint, tools FROM servers WHERE ?1 IS NULL OR name=?1 ORDER BY name")?;
    let mut rows = stmt.query([name])?;
    let mut servers = Vec::new();
    while let Some(row) = rows.next()? {
        servers.push(Server {
            name: row.get(0)?,
            generation: row.get(1)?,
            endpoint: serde_json::from_str(&row.get::<_, String>(2)?)?,
            tools: row
                .get::<_, Option<String>>(3)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
        });
    }
    Ok(servers)
}

pub(super) fn get(name: &str) -> Result<Server> {
    load(Some(name))?.pop().context("unknown MCP server")
}

pub(super) fn registrations() -> Result<std::collections::HashMap<String, i64>> {
    if !std::path::Path::new(DB).try_exists()? {
        return Ok(Default::default());
    }
    let db = Connection::open_with_flags(DB, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = db.prepare("SELECT name, generation FROM servers")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// A remove/add with the same name must not inherit an in-flight discovery.
pub(super) fn confirm(generation: i64, publish: Option<&[Tool]>) -> Result<()> {
    let db = Connection::open_with_flags(DB, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let current = if let Some(tools) = publish {
        db.execute(
            "UPDATE servers SET tools=? WHERE generation=?",
            params![serde_json::to_string(tools)?, generation],
        )? == 1
    } else {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM servers WHERE generation=?)",
            [generation],
            |row| row.get(0),
        )?
    };
    ensure!(current, "MCP registration changed during discovery");
    Ok(())
}

pub(super) fn summaries(entries: Vec<Server>, query: &str) -> Value {
    let query = query.to_lowercase();
    let mut servers = Vec::new();
    for entry in entries {
        let transport = match entry.endpoint {
            Endpoint::Stdio { .. } => "stdio",
            Endpoint::Http { .. } => "http",
        };
        let matches = entry.name.to_lowercase().contains(&query);
        let cached = entry.tools.is_some();
        let tools: Vec<_> = entry
            .tools
            .into_iter()
            .flatten()
            .filter(|tool| {
                matches
                    || tool.name.to_lowercase().contains(&query)
                    || tool
                        .description
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
            })
            .map(|tool| json!({"name": tool.name, "description": tool.description}))
            .collect();
        if matches || !tools.is_empty() {
            servers.push(json!({"server": entry.name, "transport": transport, "cached": cached, "tools": tools}));
        }
    }
    json!({"servers": servers})
}
