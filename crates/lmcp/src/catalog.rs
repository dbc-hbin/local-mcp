//! One immutable registry is shared by discovery, read-only checks and dispatch.
use crate::{browser, computer, external, workspace::Workspace};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{sync::LazyLock, time::Instant};

#[derive(Clone, Default)]
pub(crate) struct Adapters {
    stopping: tokio::sync::watch::Sender<bool>,
    browser: browser::Manager,
    computer: computer::Manager,
    external: external::Manager,
}

impl Adapters {
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    pub fn stopped(&self) -> bool {
        *self.stopping.borrow()
    }

    pub async fn shutdown(&self) {
        tokio::join!(
            self.browser.shutdown(),
            self.computer.shutdown(),
            self.external.shutdown()
        );
    }

    // Called only from a VM worker. No connection, app or child is opened for discovery.
    pub fn invoke(&self, name: &str, args: Value, deadline: Instant) -> Result<Value> {
        let (ns, method) = name
            .split_once('.')
            .ok_or_else(|| anyhow::anyhow!("invalid adapter method"))?;
        let spec = descriptor(name)?;
        let mutation = spec["readOnly"] != true;
        Workspace::snapshot(false, deadline)?.authorize(ns, mutation)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "adapter deadline exceeded");
        let mut stopping = self.stopping.subscribe();
        tokio::runtime::Handle::current().block_on(async {
            let call = tokio::time::timeout(remaining, async {
                match ns {
                    "browser" => self.browser.invoke(method, args).await,
                    "computer" => self.computer.invoke(method, args).await,
                    "mcp" => self.external.invoke(method, args).await,
                    _ => bail!("unknown adapter"),
                }
            });
            tokio::select! {
                biased;
                _ = stopping.wait_for(|v| *v) => bail!("daemon shutting down; delivery may be uncertain"),
                result = call => result.map_err(|_| anyhow::anyhow!(
                    "{name} timed out; delivery may be uncertain, do not resubmit blindly"
                ))?,
            }
        })
    }
}

fn builtin(
    description: &str,
    read_only: bool,
    required: &[&str],
    fields: &[(&str, &str)],
) -> Value {
    let mut properties = json!({"preview_bytes":{"type":"integer","minimum":1,"maximum":16777216}});
    for (field, ty) in fields {
        properties[*field] = json!({"type":ty});
    }
    json!({"description":description,"readOnly":read_only,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

static REGISTRY: LazyLock<Value> = LazyLock::new(|| {
    let mut catalog = json!({
        "tool":{
            "find":builtin("Rank snippets by English sentence embeddings on this Mac. Narrow path for broad projects. Returns scores and scan limits.",true,&["query"],&[("query","string"),("path","string"),("limit","integer")]),
            "read":builtin("Read files, documents, line ranges, proc://ID, cell://CELL_ID (non-consuming status and full continuation), operation://ID, local://ID.log or git://status|diff|log. Request an outline or BLAKE3 digest explicitly.",true,&["path"],&[("path","string"),("outline","boolean"),("hash","boolean")]),
            "glob":builtin("Find paths by glob; continue a snapshot with cursor.",true,&[],&[("path","string"),("cursor","string"),("limit","integer")]),
            "grep":builtin("Search by Rust regex or literal. For subsequent pages supply cursor instead of pattern.",true,&[],&[("pattern","string"),("literal","boolean"),("path","string"),("cursor","string"),("limit","integer")]),
            "write":builtin("Replace a text file, send exact stdin to proc://ID, or request cancellation with empty content to proc://ID/kill.",false,&["path","content"],&[("path","string"),("content","string"),("eof","boolean")]),
            "edit":builtin("Replace exactly one match or supply edits:[{oldText,newText,replaceAll?}].",false,&["path"],&[("path","string"),("oldText","string"),("newText","string"),("replaceAll","boolean"),("edits","array")]),
            "apply_patch":builtin("Apply a Codex Begin Patch / End Patch document.",false,&["input"],&[("input","string")]),
            "bash":builtin("Run Bash. timeout seconds; yield_time_ms 0..2000. background:true returns immediately. Services: name, ready:{log?,port?,timeout?}.",false,&["command"],&[("command","string"),("pty","boolean"),("background","boolean"),("timeout","integer"),("workdir","string"),("yield_time_ms","integer"),("name","string"),("ready","object")]),
            "wait":builtin("Collect unread process output; repeated completed reads return retained history.",false,&["id"],&[("id","integer"),("yield_time_ms","integer")]),
            "todo":builtin("Shared plan by project. op=view (default), init with items, append with items, start/done with task; revision checks concurrent changes.",false,&["project"],&[("project","string"),("op","string"),("items","array"),("task","string"),("revision","integer")])
        }
    });
    catalog["browser"] = browser::catalog();
    catalog["computer"] = computer::catalog();
    catalog["mcp"] = external::catalog();
    catalog
});

pub(crate) struct Registry {
    pub methods: String,
    pub descriptions: String,
}

// Only wrapper names are needed in every VM. Materialize the schemas in the
// guest on first discovery, never share mutable JavaScript objects across cells.
pub(crate) fn registry(semantic: bool) -> &'static Registry {
    fn build(semantic: bool) -> Registry {
        #[derive(serde::Serialize)]
        struct Entry<'a> {
            name: String,
            #[serde(flatten)]
            spec: &'a Value,
        }
        let mut methods = std::collections::BTreeMap::new();
        let mut entries = Vec::new();
        for (ns, group) in REGISTRY.as_object().unwrap() {
            let mut names = Vec::new();
            for (method, spec) in group.as_object().unwrap() {
                if !semantic && ns == "tool" && method == "find" {
                    continue;
                }
                names.push(method);
                entries.push(Entry {
                    name: format!("{ns}.{method}"),
                    spec,
                });
            }
            methods.insert(ns, names);
        }
        Registry {
            methods: serde_json::to_string(&methods).unwrap(),
            descriptions: serde_json::to_string(&entries).unwrap(),
        }
    }
    static ALL: LazyLock<Registry> = LazyLock::new(|| build(true));
    static BASIC: LazyLock<Registry> = LazyLock::new(|| build(false));
    if semantic { &ALL } else { &BASIC }
}

pub(crate) fn descriptor(name: &str) -> Result<&'static Value> {
    let (ns, method) = name.split_once('.').unwrap_or(("tool", name));
    REGISTRY
        .get(ns)
        .and_then(|group| group.get(method))
        .ok_or_else(|| anyhow::anyhow!("unknown method: {name}"))
}
