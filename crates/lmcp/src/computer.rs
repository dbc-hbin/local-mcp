//! One private native session owns the live macOS window and AX references.
use anyhow::{Result, ensure};
use serde_json::{Value, json};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Inspect platform support and existing grants without requesting permissions.
    Status,
}

pub(crate) async fn manage(Command::Status: Command) -> Result<Value> {
    let manager = Manager::default();
    let status = manager.invoke("capabilities", json!({})).await;
    manager.shutdown().await;
    status
}

pub(crate) fn catalog() -> Value {
    let mut methods = json!({});
    let string = json!({"type":"string","minLength":1});
    let coordinate = json!({"type":"integer","minimum":0});
    let size = json!({"type":"integer","minimum":1});
    let depth = json!({"type":"integer","minimum":0,"maximum":32});
    let mut add = |name: &str, description: &str, read: bool, fields: Value, required: &[&str]| {
        methods[name] = json!({"description":description,"readOnly":read,"inputSchema":{
            "type":"object","properties":fields,"required":required,"additionalProperties":false
        }});
    };
    add(
        "capabilities",
        "Report macOS permissions without prompting.",
        true,
        json!({}),
        &[],
    );
    add(
        "windows",
        "List up to 48 visible AX windows. App matches an exact name or bundle ID, title a substring.",
        true,
        json!({"app":string,"title":string}),
        &[],
    );
    add(
        "window",
        "Resolve one window by opaque id or a unique app/title match. Never switches focus.",
        true,
        json!({"id":string,"app":string,"title":string}),
        &[],
    );
    add(
        "ax",
        "Read a text AX tree with stable element refs.",
        true,
        json!({"id":string,"maxDepth":depth}),
        &["id"],
    );
    add(
        "axDelta",
        "Diff the latest AX generation. Omit previousGeneration for a baseline.",
        true,
        json!({"id":string,"maxDepth":depth,"previousGeneration":string}),
        &["id"],
    );
    add(
        "screenshot",
        "Capture one window as PNG and establish its pixel coordinate frame.",
        true,
        json!({"id":string}),
        &["id"],
    );
    add(
        "zoom",
        "Capture a rectangle in the last full screenshot's pixels. Keeps the full frame as click basis.",
        true,
        json!({"id":string,"x":coordinate,"y":coordinate,"width":size,"height":size}),
        &["id", "x", "y", "width", "height"],
    );
    add(
        "observe",
        "Read the AX tree and full PNG together.",
        true,
        json!({"id":string,"maxDepth":depth}),
        &["id"],
    );
    add(
        "axPress",
        "Perform native AXPress on an observed ref. Inspect after an unconfirmed action; never retry blindly.",
        false,
        json!({"id":string,"ref":string}),
        &["id", "ref"],
    );
    add(
        "click",
        "Left-click this window in full screenshot pixels, including in the background. Observe again afterwards. No takeover.",
        false,
        json!({"id":string,"x":coordinate,"y":coordinate}),
        &["id", "x", "y"],
    );
    add(
        "press",
        "Send a key chord (e.g. cmd+shift+p) to the observed window without raising it. Requires a confirmed key destination.",
        false,
        json!({"id":string,"key":string}),
        &["id", "key"],
    );
    add(
        "type",
        "Insert Unicode text into the observed window's focused field, including in the background. Does not change the clipboard.",
        false,
        json!({"id":string,"text":string}),
        &["id", "text"],
    );
    add(
        "clipboardRead",
        "Read plain text only when clipboard access will not prompt.",
        true,
        json!({}),
        &[],
    );
    add(
        "clipboardWrite",
        "Replace the system clipboard with plain text.",
        false,
        json!({"text":{"type":"string"}}),
        &["text"],
    );
    add(
        "close",
        "Discard the native session and all window and element refs.",
        false,
        json!({}),
        &[],
    );
    methods
}

#[derive(Clone, Default)]
pub(crate) struct Manager {
    #[cfg(target_os = "macos")]
    session: std::sync::Arc<tokio::sync::Mutex<Option<native::Session>>>,
}

impl Manager {
    pub(crate) async fn invoke(&self, method: &str, args: Value) -> Result<Value> {
        let methods = catalog();
        let schema = &methods[method]["inputSchema"];
        ensure!(schema.is_object(), "unknown computer method: {method}");
        let fields = args
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("expected object arguments"))?;
        for key in schema["required"].as_array().unwrap() {
            ensure!(fields.contains_key(key.as_str().unwrap()), "missing {key}");
        }
        for (key, value) in fields {
            let field = &schema["properties"][key];
            let valid = match field["type"].as_str() {
                Some("integer") => value.as_u64().is_some_and(|v| {
                    v >= field["minimum"].as_u64().unwrap_or(0)
                        && v <= field["maximum"].as_u64().unwrap_or(u32::MAX as u64)
                }),
                Some("string") => value
                    .as_str()
                    .is_some_and(|s| s.len() >= field["minLength"].as_u64().unwrap_or(0) as usize),
                _ => false,
            };
            ensure!(
                valid,
                "unsupported or invalid computer.{method} argument: {key}"
            );
        }
        if method == "close" {
            self.shutdown().await;
            return Ok(Value::Null);
        }
        #[cfg(target_os = "macos")]
        {
            let mut slot = self.session.lock().await;
            // Cancellation drops the helper, never leaving an unread reply for a later call.
            let mut session = match slot.take() {
                Some(session) => session,
                None => native::Session::start().await?,
            };
            let reply = session.request(method, args).await?;
            *slot = Some(session);
            if let Some(error) = reply.get("error").and_then(Value::as_str) {
                anyhow::bail!("{error}");
            }
            Ok(reply["result"].clone())
        }
        #[cfg(not(target_os = "macos"))]
        {
            ensure!(method == "capabilities", "Computer requires macOS");
            Ok(json!({"supported":false,"platform":std::env::consts::OS}))
        }
    }
    pub(crate) async fn shutdown(&self) {
        #[cfg(target_os = "macos")]
        if let Some(mut session) = self.session.lock().await.take() {
            let _ = session.child.kill().await;
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use anyhow::{Context, Result, ensure};
    use serde_json::{Value, json};
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        process::{Child, ChildStdout, Command},
    };

    pub(super) struct Session {
        pub child: Child,
        output: BufReader<ChildStdout>,
    }

    impl Session {
        pub async fn start() -> Result<Self> {
            let mut child = Command::new(std::env::current_exe()?)
                .arg("__computer")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("starting native Computer helper")?;
            let output = BufReader::new(child.stdout.take().unwrap());
            Ok(Self { child, output })
        }
        pub async fn request(&mut self, method: &str, args: Value) -> Result<Value> {
            let mut request = serde_json::to_vec(&json!({"method":method,"args":args}))?;
            ensure!(
                request.len() <= 1024 * 1024,
                "computer request exceeds 1 MiB"
            );
            request.push(b'\n');
            self.child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(&request)
                .await?;
            let mut line = String::new();
            ensure!(
                self.output.read_line(&mut line).await? > 0,
                "Computer helper stopped; input delivery uncertain, inspect before retrying"
            );
            Ok(serde_json::from_str(&line)?)
        }
    }
}
