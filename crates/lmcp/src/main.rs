#![forbid(unsafe_code)]

mod browser;
mod catalog;
mod computer;
mod control;
mod daemon;
mod delivery;
mod edits;
mod external;
mod jobs;
mod ledger;
mod mcp;
mod oauth;
mod patch;
mod reader;
mod results;
mod runtime;
mod search;
mod tools;
mod tunnel;
mod workspace;

use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use jobs::Query;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "lmcp", version, about = "Local MCP daemon and client")]
struct Cli {
    /// Private data directory (default: ~/.local-mcp)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Print machine-readable responses
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Prepare the private runtime directory without starting a daemon
    Init,
    /// Start a background daemon or reuse the running instance
    Start,
    /// Run the daemon in the foreground
    Serve,
    /// Query the live daemon
    Status,
    /// Stop exactly the connected instance
    Stop,
    /// Stop and replace the current daemon
    Restart,
    /// Connect a local MCP client to an existing daemon
    Stdio,
    /// Register and rotate references to runtime secrets
    #[command(subcommand)]
    Key(tunnel::KeyCommand),
    /// Manage independent OpenAI Secure MCP Tunnel connections
    #[command(subcommand)]
    Tunnel(tunnel::Command),
    /// Configure the protected HTTP endpoint and decide pending authorizations
    #[command(subcommand)]
    Oauth(oauth::Command),
    /// Register local or HTTP MCP servers
    #[command(subcommand)]
    Mcp(external::Command),
    /// Select an explicitly approved Chrome endpoint or isolated browser mode
    #[command(subcommand)]
    Browser(browser::Command),
    /// Inspect native desktop support and permission status
    #[command(subcommand)]
    Computer(computer::Command),
    /// Check local runtime prerequisites without opening a remote connection
    Doctor,
    /// Read the tail of this daemon's diagnostics
    Logs {
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u32).range(1..=1000))]
        lines: u32,
    },
    /// Inspect recent operation receipts or a single operation and its child calls
    Operations { id: Option<String> },
    /// List jobs or inspect a retained job
    Jobs {
        #[command(subcommand)]
        action: Option<JobCommand>,
    },
    /// Manage shell processes by job ID
    #[command(subcommand)]
    Terminal(TerminalCommand),
    /// Manage approved directories for all connected clients
    #[command(subcommand)]
    Root(workspace::RootCommand),
    /// Inspect or change live workspace policy
    #[command(subcommand)]
    Config(workspace::ConfigCommand),
}

#[derive(Args)]
struct JobId {
    #[arg(value_parser = clap::value_parser!(u64).range(1..=9_007_199_254_740_991))]
    id: u64,
}

#[derive(Subcommand)]
enum JobCommand {
    List,
    /// Show the current job status
    Show(JobId),
    /// Print retained output without consuming it
    Logs(JobId),
    /// Request cancellation of a running job
    Cancel(JobId),
}

#[derive(Subcommand)]
enum TerminalCommand {
    List,
    /// Request cancellation of a running shell process
    Stop(JobId),
}

async fn query_jobs(query: Query, json: bool) -> Result<()> {
    let value = control::connect().await?.jobs(query).await?;
    if json {
        println!("{value}");
    } else if let Some(output) = value["output"].as_str() {
        io::stdout().lock().write_all(output.as_bytes())?;
    } else {
        let rows = match &value {
            Value::Array(rows) => rows.as_slice(),
            row => std::slice::from_ref(row),
        };
        if rows.is_empty() {
            println!("No jobs.");
        }
        for row in rows {
            let id = row["id"].as_u64().context("missing job ID")?;
            let status = row["status"].as_str().context("missing job status")?;
            let mode = if row["pty"].as_bool().context("missing job mode")? {
                "pty"
            } else {
                "pipe"
            };
            print!("{id}\t{status}\t{mode}");
            if let Some(code) = row["exit_code"].as_i64() {
                print!("\texit {code}");
            }
            println!();
        }
    }
    Ok(())
}

fn enter_data_dir(path: Option<PathBuf>, create: bool) -> Result<PathBuf> {
    let dir = match path {
        Some(path) => path,
        None => env::home_dir()
            .context("cannot locate home; pass --data-dir")?
            .join(".local-mcp"),
    };
    ensure!(dir.is_absolute(), "--data-dir must be an absolute path");
    let run = dir.join("run");
    for path in [&dir, &run] {
        if create {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("cannot access {}", path.display()))?;
        ensure!(
            meta.is_dir()
                && meta.uid() == rustix::process::geteuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "{} must be a private directory owned by this user (0700)",
            path.display()
        );
    }
    let dir = dir.canonicalize()?;
    // A relative Unix socket address also works with long macOS home and temp paths.
    // Set the directory once, before starting Tokio threads.
    env::set_current_dir(run)?;
    Ok(dir)
}

fn report(value: Value, json: bool) -> Result<()> {
    if json {
        println!("{value}");
    } else {
        println!("{value:#}");
    }
    Ok(())
}

fn logs(lines: u32, json: bool) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let mut log = fs::File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open("daemon.log")?;
    let meta = log.metadata()?;
    ensure!(meta.is_file(), "expected regular log file");
    let offset = meta.len().saturating_sub(1024 * 1024);
    log.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    log.take(1024 * 1024).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut tail: Vec<_> = text.lines().rev().take(lines as usize).collect();
    tail.reverse();
    if json {
        report(json!({"lines":tail,"byte_offset":offset}), true)
    } else {
        for line in tail {
            println!("{line}");
        }
        Ok(())
    }
}

fn block_on<T>(task: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(task)
}

fn run(command: Command, dir: &Path, json: bool) -> Result<()> {
    match command {
        Command::Key(_) | Command::Tunnel(_) => {
            let mutation = !matches!(
                command,
                Command::Key(tunnel::KeyCommand::List) | Command::Tunnel(tunnel::Command::List)
            );
            let response = match command {
                Command::Key(op) => tunnel::key(op)?,
                Command::Tunnel(op) => tunnel::manage(op)?,
                _ => unreachable!(),
            };
            // Closing the connection manager without a change needs no reload.
            if response.is_null() {
                return Ok(());
            }
            if mutation && tunnel::supervisor_live().context(
                "changes saved, but daemon status could not be checked; verify tunnel status before retrying",
            )? {
                let message = "changes saved, but the running daemon could not be notified; check tunnel status and restart the daemon";
                block_on(async { control::connect().await?.reload_tunnels().await })
                    .context(message)?;
            }
            report(response, json)
        }
        Command::Serve => block_on(daemon::serve(dir, json)),
        Command::Stdio => block_on(control::stdio()),
        Command::Oauth(op) => report(block_on(oauth::manage(op))?, json),
        Command::Mcp(op) => report(block_on(external::manage(op))?, json),
        Command::Browser(op) => report(block_on(browser::manage(op))?, json),
        Command::Computer(op) => report(block_on(computer::manage(op))?, json),
        Command::Logs { lines } => logs(lines, json),
        Command::Doctor => block_on(async {
            let daemon = match control::connect().await {
                Ok(c) => json!(c.status().await?),
                Err(e) => json!({"unavailable":e.to_string()}),
            };
            let ws =
                workspace::Workspace::snapshot(false, std::time::Instant::now() + control::PROBE)?;
            report(
                json!({"version":env!("CARGO_PKG_VERSION"),"daemon":daemon,"sqlite":rusqlite::version(),"tunnel_client":"native","policy":ws.settings(),"platform":env::consts::OS}),
                json,
            )
        }),
        Command::Operations { id } => report(ledger::inspect(id.as_deref())?, json),
        Command::Terminal(TerminalCommand::List) => block_on(query_jobs(Query::List, json)),
        Command::Terminal(TerminalCommand::Stop(job)) => {
            block_on(query_jobs(Query::Cancel(job.id), json))
        }
        Command::Jobs { action } => {
            let query = match action.unwrap_or(JobCommand::List) {
                JobCommand::List => Query::List,
                JobCommand::Show(job) => Query::Show(job.id),
                JobCommand::Logs(job) => Query::Logs(job.id),
                JobCommand::Cancel(job) => Query::Cancel(job.id),
            };
            block_on(query_jobs(query, json))
        }
        Command::Root(op) => workspace::manage(workspace::Command::Root(op), dir, json),
        Command::Config(op) => workspace::manage(workspace::Command::Config(op), dir, json),
        Command::Init => {
            if json {
                println!("{}", json!({"data_dir": dir}));
            } else {
                println!("initialized {}", dir.display());
            }
            Ok(())
        }
        Command::Status => {
            block_on(async { control::connect().await?.status().await?.print(json) })
        }
        Command::Start | Command::Restart | Command::Stop => block_on(async {
            // Serialize CLI transitions only. The daemon owns a different, lifetime lock.
            let transition = daemon::private_file("transition.lock")?;
            transition.lock()?;
            if matches!(command, Command::Stop) {
                let instance_id = control::connect().await?.stop().await?;
                if json {
                    println!("{}", json!({"instance_id":instance_id,"stopped":true}));
                } else {
                    println!("stopped {instance_id}");
                }
                return Ok(());
            }
            daemon::start(dir, matches!(command, Command::Restart))
                .await?
                .print(json)
        }),
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    {
        if let Some(code) = reader::pdf::worker() {
            return code;
        }
        if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__computer")) {
            return lmcp_desktop::serve();
        }
    }
    let cli = Cli::parse();
    let result = (|| -> Result<()> {
        let create = matches!(
            cli.command,
            Command::Init
                | Command::Start
                | Command::Restart
                | Command::Serve
                | Command::Root(_)
                | Command::Config(_)
                | Command::Key(_)
                | Command::Tunnel(_)
                | Command::Oauth(_)
                | Command::Mcp(_)
                | Command::Browser(_)
                | Command::Computer(_)
                | Command::Doctor
        );
        let dir = enter_data_dir(cli.data_dir, create)?;
        run(cli.command, &dir, cli.json)
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let code = match err.downcast_ref::<io::Error>().map(io::Error::kind) {
                Some(io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => 3,
                _ => 1,
            };
            if cli.json {
                eprintln!("{}", json!({"error":format!("{err:#}")}));
            } else {
                eprintln!("lmcp: {err:#}");
            }
            ExitCode::from(code)
        }
    }
}
