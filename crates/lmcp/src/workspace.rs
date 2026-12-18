//! The CLI and file tools share one lock and one persisted permission source.
//! The run directory is private and selected before any worker threads start.
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use cap_std::fs::{Dir, Metadata, MetadataExt as _};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const CONFIG: &str = "../config.toml";

#[derive(Subcommand)]
pub enum RootCommand {
    /// Approve a directory for file tools (the first root resolves relative paths)
    Add { path: PathBuf },
    /// Revoke an approved directory
    Remove { path: PathBuf },
    /// Print approved directories, in resolution order
    List,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    Get,
    /// Change a workspace or tool permission (true or false)
    Set {
        #[arg(value_enum)]
        key: Setting,
        #[arg(action=clap::ArgAction::Set)]
        value: bool,
    },
}

#[derive(Clone, clap::ValueEnum)]
pub enum Setting {
    ReadOnly,
    /// Allow local absolute paths outside approved folders, excluding daemon data
    AllFiles,
    Shell,
    External,
    Computer,
    Browser,
    Semantic,
}

#[derive(Default, Deserialize, Serialize)]
struct Config {
    #[serde(default)]
    workspace: Policy,
    #[serde(default)]
    tools: Tools,
    #[serde(flatten)]
    other: toml::Table,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Tools {
    all_files: bool,
    shell: bool,
    external: bool,
    computer: bool,
    browser: bool,
    semantic: bool,
    #[serde(flatten)]
    other: toml::Table,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(default)]
    roots: Vec<PathBuf>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    revision: String,
}

fn load() -> Result<Config> {
    match fs::read_to_string(CONFIG) {
        Ok(data) => {
            toml::from_str(&data).map_err(|_| anyhow::anyhow!("invalid workspace configuration"))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.into()),
    }
}

fn save(config: &Config) -> Result<()> {
    let data = toml::to_string_pretty(config)?;
    let tmp = format!("../.config-{}.tmp", Uuid::new_v4());
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(data.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, CONFIG));
    if result.is_err() {
        fs::remove_file(&tmp)?;
    }
    result?;
    File::open("..")?.sync_all()?;
    Ok(())
}

fn canonical_root(path: &Path, data: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "root must be an absolute directory");
    let root = path.canonicalize().context("approved folder unavailable")?;
    ensure!(root.is_dir(), "root is not a directory");
    ensure!(
        !data.starts_with(&root) && !root.starts_with(data),
        "workspace and daemon data must be disjoint"
    );
    Ok(root)
}

pub enum Command {
    Root(RootCommand),
    Config(ConfigCommand),
}

pub fn manage(command: Command, data: &Path, json: bool) -> Result<()> {
    let guard = crate::daemon::private_file("workspace.lock")?;
    guard.lock()?;
    let mut config = load()?;
    let policy = &mut config.workspace;
    let changed = match command {
        Command::Root(RootCommand::Add { path }) => {
            let root = canonical_root(&path, data)?;
            if policy.roots.contains(&root) {
                false
            } else {
                ensure!(
                    !policy
                        .roots
                        .iter()
                        .any(|other| other.starts_with(&root) || root.starts_with(other)),
                    "approved folders must not overlap"
                );
                policy.roots.push(root);
                true
            }
        }
        Command::Root(RootCommand::Remove { path }) => {
            let root = if policy.roots.contains(&path) {
                path
            } else {
                path.canonicalize().unwrap_or(path)
            };
            let index = policy
                .roots
                .iter()
                .position(|r| *r == root)
                .context("root not approved")?;
            policy.roots.remove(index);
            true
        }
        Command::Config(ConfigCommand::Set { key, value }) => {
            let flag = match key {
                Setting::ReadOnly => &mut policy.read_only,
                Setting::AllFiles => &mut config.tools.all_files,
                Setting::Shell => &mut config.tools.shell,
                Setting::External => &mut config.tools.external,
                Setting::Computer => &mut config.tools.computer,
                Setting::Browser => &mut config.tools.browser,
                Setting::Semantic => {
                    ensure!(
                        !value || crate::search::available(),
                        "no local English sentence embedding model available"
                    );
                    &mut config.tools.semantic
                }
            };
            std::mem::replace(flag, value) != value
        }
        Command::Root(RootCommand::List) | Command::Config(ConfigCommand::Get) => false,
    };
    if changed {
        policy.revision = Uuid::new_v4().to_string();
        save(&config)?;
    }
    if json {
        let mut report = serde_json::to_value(&config.workspace)?;
        report["all_files"] = config.tools.all_files.into();
        report["shell"] = config.tools.shell.into();
        report["external"] = config.tools.external.into();
        report["computer"] = config.tools.computer.into();
        report["browser"] = config.tools.browser.into();
        report["semantic"] = config.tools.semantic.into();
        println!("{report}");
    } else {
        println!("read-only: {}", config.workspace.read_only);
        println!("all-files: {}", config.tools.all_files);
        println!("shell: {}", config.tools.shell);
        println!("semantic: {}", config.tools.semantic);
        println!(
            "external: {}\ncomputer: {}\nbrowser: {}",
            config.tools.external, config.tools.computer, config.tools.browser
        );
        for root in config.workspace.roots {
            println!("{}", root.display());
        }
    }
    Ok(())
}

pub struct Workspace {
    roots: Vec<(PathBuf, Dir)>,
    approved: usize,
    private_dir: (u64, u64),
    tools: Tools,
    read_only: bool,
    revision: String,
    deadline: Instant,
    _guard: File,
}

impl Workspace {
    pub fn open(write: bool, deadline: Instant) -> Result<Self> {
        let ws = Self::snapshot(write, deadline)?;
        ensure!(
            !ws.roots.is_empty(),
            "no approved folder; run lmcp root add <absolute-path>"
        );
        Ok(ws)
    }

    // Non-file cells can have an empty workspace. They still need a revision for replay.
    pub(crate) fn snapshot(write: bool, deadline: Instant) -> Result<Self> {
        let guard = crate::daemon::private_file("workspace.lock")?;
        if write {
            guard.lock()?;
        } else {
            guard.lock_shared()?;
        }
        let config = load()?;
        let policy = config.workspace;
        ensure!(!write || !policy.read_only, "workspace is read-only");
        let data = fs::canonicalize("..")?;
        let mut roots = Vec::new();
        let mut revision = serde_json::to_string(&(&policy, config.tools.shell))?;
        if config.tools.semantic {
            revision.push_str(":semantic");
        }
        if config.tools.external || config.tools.computer || config.tools.browser {
            revision.push_str(&serde_json::to_string(&(
                config.tools.external,
                config.tools.computer,
                config.tools.browser,
            ))?);
        }
        let approved = policy.roots.len();
        let mut paths = policy.roots;
        if config.tools.all_files {
            revision.push_str(":all-files");
            // Explicit roots still determine the default working directory.
            if paths.is_empty() {
                let home = std::env::home_dir()
                    .context("cannot locate home")?
                    .canonicalize()?;
                ensure!(!home.starts_with(&data), "home is inside daemon data");
                paths.push(home);
            }
            paths.push(PathBuf::from("/"));
        }
        let private = fs::metadata("..")?;
        for (index, root) in paths.into_iter().enumerate() {
            let real = if index < approved {
                canonical_root(&root, &data)?
            } else {
                root.clone()
            };
            ensure!(
                root == real,
                "approved folder changed; reapprove its canonical path"
            );
            let handle = File::open(&real)?;
            let meta = handle.metadata()?;
            ensure!(
                meta.is_dir() && real.canonicalize()? == real,
                "approved directory changed"
            );
            revision.push_str(&format!(":{}:{}", meta.dev(), meta.ino()));
            roots.push((real, Dir::from_std_file(handle)));
        }
        let ws = Self {
            roots,
            approved,
            private_dir: (private.dev(), private.ino()),
            tools: config.tools,
            read_only: policy.read_only,
            revision,
            deadline,
            _guard: guard,
        };
        ws.check()?;
        Ok(ws)
    }

    // The directory is a launch location, not a sandbox for arbitrary shell commands.
    // A shared guard pins the live policy during admission, never across a process wait.
    pub fn shell(mutate: bool, deadline: Instant) -> Result<Self> {
        let ws = Self::open(false, deadline)?;
        ensure!(
            ws.tools.shell,
            "shell is disabled; opt in locally with lmcp config set shell true"
        );
        ensure!(!mutate || !ws.read_only, "workspace is read-only");
        Ok(ws)
    }

    pub(crate) fn semantic(&self) -> bool {
        self.tools.semantic && crate::search::available()
    }

    pub(crate) fn settings(&self) -> serde_json::Value {
        serde_json::json!({"semantic":self.tools.semantic,"roots":self.approved,"all_files":self.tools.all_files,"read_only":self.read_only,"shell":self.tools.shell,"external":self.tools.external,"browser":self.tools.browser,"computer":self.tools.computer})
    }

    pub(crate) fn authorize(&self, namespace: &str, mutate: bool) -> Result<()> {
        let enabled = match namespace {
            "computer" => self.tools.computer,
            "browser" => self.tools.browser,
            "mcp" => self.tools.external,
            "tool" => true,
            _ => bail!("unknown tool namespace"),
        };
        ensure!(
            enabled,
            "{namespace} disabled; opt in with lmcp config set {} true",
            if namespace == "mcp" {
                "external"
            } else {
                namespace
            }
        );
        ensure!(!mutate || !self.read_only, "workspace is read-only");
        self.check()
    }

    pub fn workdir(&self, path: &str) -> Result<PathBuf> {
        let (base, dir, relative) = self.locate(path)?;
        let absolute = base.join(&relative);
        let checked = dir.open_dir(&relative)?.into_std_file().metadata()?;
        let actual = fs::metadata(&absolute)?;
        ensure!(
            (checked.dev(), checked.ino()) == (actual.dev(), actual.ino()),
            "workdir changed"
        );
        Ok(absolute)
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            Instant::now() < self.deadline,
            "file tool deadline exceeded"
        );
        Ok(())
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    // Compare directory identity, not spelling: macOS also accepts case aliases.
    pub(crate) fn is_private(&self, meta: &Metadata) -> bool {
        (meta.dev(), meta.ino()) == self.private_dir
    }

    pub fn resolve(&self, path: &str) -> Result<(&Dir, PathBuf)> {
        let (_, dir, relative) = self.locate(path)?;
        Ok((dir, relative))
    }

    fn locate(&self, path: &str) -> Result<(&Path, &Dir, PathBuf)> {
        ensure!(
            path.len() <= 4096 && !path.contains('\0'),
            "invalid workspace path"
        );
        let requested = Path::new(path);
        let (base, root, relative) = if requested.is_absolute() {
            self.roots
                .iter()
                .find_map(|(base, dir)| {
                    requested
                        .strip_prefix(base)
                        .ok()
                        .map(|tail| (base, dir, tail))
                })
                .context("path is not inside an approved folder")?
        } else {
            (&self.roots[0].0, &self.roots[0].1, requested)
        };
        let mut clean = PathBuf::new();
        for part in relative.components() {
            match part {
                Component::CurDir => continue,
                Component::Normal(name) => clean.push(name),
                _ => bail!("parent traversal is not allowed"),
            }
            match root.symlink_metadata(&clean) {
                Ok(meta) => {
                    ensure!(!self.is_private(&meta), "daemon data is private");
                    ensure!(
                        !meta.is_symlink(),
                        "symbolic links are not allowed in workspace paths"
                    );
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        if clean.as_os_str().is_empty() {
            clean.push(".");
        }
        Ok((base, root, clean))
    }
}
