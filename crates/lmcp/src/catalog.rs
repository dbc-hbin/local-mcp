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

fn builtin(description: &str, read_only: bool, required: &[&str], mut properties: Value) -> Value {
    properties["preview_bytes"] = json!({"type":"integer","minimum":1,"maximum":16777216});
    json!({"description":description,"readOnly":read_only,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

static REGISTRY: LazyLock<Value> = LazyLock::new(|| {
    let string = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let limit = json!({"type":"integer","minimum":1,"maximum":500,"default":50});
    let gitignore =
        json!({"type":"boolean","default":true,"description":"Respect .gitignore files."});
    let yield_ms = json!({"type":"integer","minimum":0,"maximum":2000,"default":1000});
    let items =
        json!({"type":"array","items":{"type":"string","minLength":1},"minItems":1,"maxItems":256});
    let replacement =
        json!({"oldText":{"type":"string","minLength":1},"newText":string,"replaceAll":boolean});
    let mut edit = replacement.clone();
    edit["path"] = string.clone();
    edit["edits"] = json!({"type":"array","minItems":1,"items":{
        "type":"object","properties":replacement,"required":["oldText","newText"],"additionalProperties":false
    }});
    let mut catalog = json!({
        "tool":{
            "find":builtin("Rank snippets by English sentence embeddings on this Mac. Prefer verbatim grep_keywords matches within the semantic candidates.",true,&["query"],json!({
                "query":string,"path":string,"limit":{"type":"integer","minimum":1,"maximum":64,"default":8},
                "grep_keywords":{"type":"array","items":{"type":"string","minLength":1},"maxItems":32}
            })),
            "read":builtin("Read files, documents, :N-M, :N+count, :-N or comma ranges, proc://ID, cell://CELL_ID (non-consuming), operation://ID, local://ID.log or git://status|diff|log. Request an outline or BLAKE3 digest explicitly.",true,&["path"],json!({"path":string,"outline":boolean,"hash":boolean})),
            "glob":builtin("Find files under the workspace root. Separate paths with ; and exclude with !glob. Continue with cursor and optional limit only.",true,&[],json!({
                "path":string,"cursor":string,"limit":limit,"hidden":{"type":"boolean","default":true},"gitignore":gitignore
            })),
            "grep":builtin("Search a Rust regex or literal. Separate paths with ; and exclude with !glob. Invalid regex syntax falls back to literal with scan.warning. Continue with cursor and optional limit only.",true,&[],json!({
                "pattern":string,"literal":boolean,"path":string,"cursor":string,"limit":limit,"gitignore":gitignore,
                "case":{"type":"boolean","default":true,"description":"Case-sensitive matching."},
                "skip":{"type":"integer","minimum":0,"description":"Skip this many matching files before paging hits."}
            })),
            "write":builtin("Replace a text file, send exact stdin to proc://ID, or request cancellation with empty content to proc://ID/kill.",false,&["path","content"],json!({"path":string,"content":string,"eof":boolean})),
            "edit":builtin("Replace one match or supply a nonempty edits array.",false,&["path"],edit),
            "apply_patch":builtin("Apply a Codex Begin Patch / End Patch document.",false,&["input"],json!({"input":string})),
            "bash":builtin("Run Bash. timeout seconds; background:true returns immediately. Named services may use ready, not timeout or background.",false,&["command"],json!({
                "command":string,"pty":boolean,"background":boolean,"workdir":string,"yield_time_ms":yield_ms,
                "timeout":{"type":"integer","minimum":0,"maximum":86400},
                "notify":{"type":"string","minLength":1,"description":"Regex for output lines after backgrounding; does not background a call."},
                "name":{"type":"string","pattern":"^[A-Za-z0-9._-]{1,48}$"},
                "ready":{"type":"object","additionalProperties":false,"anyOf":[{"required":["log"]},{"required":["port"]}],
                    "dependentRequired":{"host":["port"]},
                    "properties":{"log":{"type":"string","minLength":1},"host":{"type":"string","description":"localhost or loopback IP"},
                        "port":{"type":"integer","minimum":1,"maximum":65535},"timeout":{"type":"integer","minimum":1,"maximum":3600,"default":30}}}
            })),
            "wait":builtin("Collect unread process output; repeated completed reads return retained history.",false,&["id"],json!({"id":{"type":"integer"},"yield_time_ms":yield_ms})),
            "todo":builtin("Shared project plan. init with items or phased list; append items to a phase. start one task; done/drop/rm by task names or phase. Supply current revision to replace a plan.",false,&["project"],json!({
                "project":{"type":"string","pattern":"^[A-Za-z0-9._-]{1,128}$"},"op":{"type":"string","enum":["view","init","append","start","done","drop","rm"],"default":"view"},
                "phase":string,"items":items,"task":{"oneOf":[string,items]},"revision":{"type":"integer","minimum":0},
                "list":{"type":"array","minItems":1,"maxItems":256,"items":{"type":"object","required":["phase","items"],
                    "properties":{"phase":string,"items":items},"additionalProperties":false}}
            }))
        }
    });
    for name in ["grep", "glob"] {
        catalog["tool"][name]["inputSchema"]["if"] = json!({"required":["cursor"]});
        catalog["tool"][name]["inputSchema"]["then"] = json!({
            "propertyNames":{"enum":["cursor","limit","preview_bytes"]}
        });
    }
    catalog["tool"]["grep"]["inputSchema"]["else"] = json!({"required":["pattern"]});
    catalog["tool"]["edit"]["inputSchema"]["if"] = json!({"required":["edits"]});
    catalog["tool"]["edit"]["inputSchema"]["then"] = json!({
        "propertyNames":{"enum":["path","edits","preview_bytes"]}
    });
    catalog["tool"]["edit"]["inputSchema"]["else"] = json!({"required":["oldText","newText"]});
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
