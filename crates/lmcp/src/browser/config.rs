//! Only the local CLI can choose a process or approve an existing Chrome endpoint.
use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command as Process},
    time::timeout,
};
use url::Url;
use uuid::Uuid;

const CONFIG: &str = "../browser.toml";

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Show configuration without opening a browser
    Config,
    /// Approve a browser for the next browser tool call (existing requires Chrome's consent)
    Connect {
        #[arg(value_enum)]
        mode: Mode,
        /// Absolute Chrome or Chromium executable for a private browser
        #[arg(long)]
        executable: Option<PathBuf>,
        /// Approved numeric loopback CDP HTTP origin or browser WebSocket URL
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Clear approval. The daemon releases its connection on next use or shutdown.
    Disconnect,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Headless,
    Headed,
    Existing,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub generation: String,
    mode: Mode,
    executable: Option<PathBuf>,
    endpoint: Option<String>,
}

fn loopback(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            }
            && url.port().is_some_and(|p| p != 0)
            && match url.scheme() {
                "http" => url.path() == "/",
                "ws" =>
                    url.path() == "/devtools/browser"
                        || url
                            .path()
                            .strip_prefix("/devtools/browser/")
                            .is_some_and(|id| !id.is_empty() && !id.contains('/')),
                _ => false,
            },
        "expected http://127.0.0.1:PORT or ws://127.0.0.1:PORT/devtools/browser/ID"
    );
    Ok(url)
}

impl Config {
    fn validate(&self) -> Result<()> {
        match self.mode {
            Mode::Existing => {
                ensure!(
                    self.executable.is_none(),
                    "existing Chrome does not accept --executable"
                );
                loopback(
                    self.endpoint
                        .as_deref()
                        .context("existing requires --endpoint")?,
                )?;
            }
            _ => {
                ensure!(self.endpoint.is_none(), "only existing accepts --endpoint");
                if let Some(path) = &self.executable {
                    ensure!(
                        path.is_absolute() && path.is_file(),
                        "--executable must be an absolute file path"
                    );
                }
            }
        }
        Ok(())
    }

    pub(super) async fn start(&self) -> Result<(Url, Option<Child>)> {
        if let Some(endpoint) = &self.endpoint {
            return Ok((discover(loopback(endpoint)?).await?, None));
        }
        let headless = self.mode == Mode::Headless;
        let (binary, profile) = tokio::task::spawn_blocking({
            let binary = self.executable.clone();
            move || -> Result<_> {
                let binary = binary
                    .or_else(|| {
                        [
                            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                            "/Applications/Chromium.app/Contents/MacOS/Chromium",
                            "/usr/bin/google-chrome",
                            "/usr/bin/chromium",
                            "/usr/bin/chromium-browser",
                        ]
                        .into_iter()
                        .map(PathBuf::from)
                        .find(|path| path.is_file())
                    })
                    .context("Chrome not found; specify --executable")?;
                let profile = fs::canonicalize("..")?.join(if headless {
                    "chrome-headless"
                } else {
                    "chrome-headed"
                });
                match fs::DirBuilder::new().mode(0o700).create(&profile) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                    result => result?,
                }
                let meta = fs::symlink_metadata(&profile)?;
                ensure!(
                    meta.is_dir()
                        && meta.uid() == rustix::process::geteuid().as_raw()
                        && meta.mode() & 0o077 == 0,
                    "Chrome profile must be private"
                );
                Ok((binary, profile))
            }
        })
        .await??;
        let mut cmd = Process::new(binary);
        cmd.env_clear();
        for key in [
            "HOME",
            "PATH",
            "TMPDIR",
            "LANG",
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if headless {
            cmd.arg("--headless=new");
        }
        let mut child = cmd
            .arg(format!(
                "--user-data-dir={}",
                profile.to_str().context("invalid profile path")?
            ))
            .args([
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "about:blank",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting private Chrome")?;
        // Use the endpoint announced by this process, never an old DevToolsActivePort file.
        let mut stderr = BufReader::new(child.stderr.take().context("Chrome stderr missing")?);
        let endpoint = timeout(Duration::from_secs(10), async {
            let mut line = Vec::new();
            while stderr.read_until(b'\n', &mut line).await? != 0 {
                if let Some(url) = String::from_utf8_lossy(&line)
                    .trim()
                    .strip_prefix("DevTools listening on ")
                {
                    return loopback(url);
                }
                line.clear();
            }
            bail!("private Chrome exited before announcing CDP")
        })
        .await
        .context("Chrome startup timed out")??;
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
        ensure!(endpoint.scheme() == "ws", "invalid Chrome announcement");
        Ok((endpoint, Some(child)))
    }
}

async fn discover(base: Url) -> Result<Url> {
    if base.scheme() == "ws" {
        return Ok(base);
    }
    let mut response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(base.join("/json/version")?)
        .send()
        .await?;
    ensure!(
        response.status().is_success(),
        "CDP discovery failed; check Chrome approval"
    );
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= 65536,
            "CDP discovery response too large"
        );
        data.extend_from_slice(&chunk);
    }
    let info: Value = serde_json::from_slice(&data)?;
    let ws = loopback(
        info["webSocketDebuggerUrl"]
            .as_str()
            .context("missing Chrome browser WebSocket")?,
    )?;
    ensure!(
        ws.scheme() == "ws" && ws.host() == base.host() && ws.port() == base.port(),
        "CDP endpoint differs from approved address"
    );
    Ok(ws)
}

pub(super) async fn load() -> Result<Option<Config>> {
    tokio::task::spawn_blocking(|| {
        let data = match fs::read_to_string(CONFIG) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let config: Config = toml::from_str(&data).context("invalid browser configuration")?;
        config.validate()?;
        Ok(Some(config))
    })
    .await?
}

pub(crate) async fn manage(command: Command) -> Result<Value> {
    let config = match command {
        Command::Config => load().await?,
        Command::Disconnect => {
            match tokio::fs::remove_file(CONFIG).await {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                other => other?,
            }
            None
        }
        Command::Connect {
            mode,
            executable,
            endpoint,
        } => Some(
            tokio::task::spawn_blocking(move || -> Result<_> {
                let config = Config {
                    mode,
                    executable,
                    endpoint,
                    generation: Uuid::new_v4().to_string(),
                };
                config.validate()?;
                let data = toml::to_string(&config)?;
                let tmp = format!("../.browser-{}.tmp", config.generation);
                let mut file = fs::File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)?;
                if let Err(e) = file
                    .write_all(data.as_bytes())
                    .and_then(|_| file.sync_all())
                    .and_then(|_| fs::rename(&tmp, CONFIG))
                {
                    let _ = fs::remove_file(&tmp);
                    return Err(e.into());
                }
                Ok(config)
            })
            .await??,
        ),
    };
    Ok(match config {
        Some(config) => {
            json!({"configured":true,"mode":config.mode,"executable":config.executable,"endpoint":config.endpoint})
        }
        None => json!({"configured":false}),
    })
}
