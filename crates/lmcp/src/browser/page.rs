use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::cdp::Cdp;

// Unique across tabs and snapshots; the tab handle itself changes across actors.
static NEXT_REF: AtomicU64 = AtomicU64::new(1);

impl Cdp {
    pub(super) async fn snapshot(&mut self, id: &str, mut info: Value) -> Result<Value> {
        let revision = self.tab(id)?.revision;
        let tree = self
            .page(id, "Accessibility.getFullAXTree", json!({}))
            .await?;
        let mut refs = HashMap::new();
        let mut nodes = Vec::new();
        // Chrome emits parents before their children. Collapse ignored wrappers
        // while retaining parent indices into the compact array.
        let mut parents = HashMap::<&str, usize>::new();
        for node in tree["nodes"]
            .as_array()
            .context("missing Chrome accessibility tree")?
        {
            let role = node["role"]["value"].as_str().unwrap_or_default();
            let name = node["name"]["value"].as_str().unwrap_or_default();
            let node_id = node["nodeId"].as_str().context("missing AX node ID")?;
            let parent = node["parentId"]
                .as_str()
                .and_then(|id| parents.get(id))
                .copied();
            if node["ignored"] == true
                || role == "InlineTextBox"
                || (name.is_empty() && matches!(role, "generic" | "none" | ""))
            {
                if let Some(parent) = parent {
                    parents.insert(node_id, parent);
                }
                continue;
            }
            let mut item = json!({"role":role,"name":name});
            if let Some(parent) = parent {
                item["parent"] = json!(parent);
            }
            parents.insert(node_id, nodes.len());
            if let Some(backend) = node["backendDOMNodeId"].as_i64() {
                let key = format!("e{}", NEXT_REF.fetch_add(1, Ordering::Relaxed));
                item["ref"] = json!(key);
                refs.insert(key, backend);
            }
            if let Some(value) = node["value"].get("value") {
                item["value"] = value.clone();
            }
            if let Some(props) = node["properties"].as_array() {
                for prop in props {
                    if let Some(
                        key @ ("checked" | "expanded" | "disabled" | "selected" | "focused"
                        | "required" | "level"),
                    ) = prop["name"].as_str()
                    {
                        item[key] = prop["value"]["value"].clone();
                    }
                }
            }
            nodes.push(item);
        }
        let tab = self.tabs.get_mut(id).context("stale browser tab")?;
        ensure!(
            tab.revision == revision,
            "page changed during snapshot; observe again"
        );
        tab.refs = refs;
        info["nodes"] = Value::Array(nodes);
        Ok(info)
    }

    pub(super) async fn evaluate(&mut self, id: &str, expression: &str) -> Result<Value> {
        let reply = self
            .page(
                id,
                "Runtime.evaluate",
                json!({"expression":expression,"returnByValue":true,"awaitPromise":true}),
            )
            .await?;
        result(reply)
    }

    pub(super) async fn input(&mut self, id: &str, key: &str, text: Option<&str>) -> Result<Value> {
        let backend = *self
            .tab(id)?
            .refs
            .get(key)
            .context("stale or unknown element ref; snapshot this tab again")?;
        let frame_id = self
            .tab(id)?
            .frame
            .as_deref()
            .context("missing main frame")?;
        let world = self
            .page(
                id,
                "Page.createIsolatedWorld",
                json!({"frameId":frame_id,"worldName":"lmcp-input"}),
            )
            .await?;
        let context = world["executionContextId"]
            .as_i64()
            .context("missing isolated context")?;
        let node = self
            .page(
                id,
                "DOM.resolveNode",
                json!({"backendNodeId":backend,"executionContextId":context}),
            )
            .await
            .context("element no longer available; snapshot again")?;
        let object = node["object"]["objectId"]
            .as_str()
            .context("element unavailable")?;
        // Resolve and act on this exact node, never the current focus or a guessed coordinate.
        let action = if self.tab(id)?.refs.contains_key(key) {
            let args = json!({
                "objectId":object,
                "functionDeclaration":INPUT,
                "arguments":[{"value":text}],
                "returnByValue":true
            });
            self.page(id, "Runtime.callFunctionOn", args)
                .await
                .and_then(result)
        } else {
            Err(anyhow::anyhow!("page changed; snapshot again"))
        };
        let _ = self
            .page(id, "Runtime.releaseObject", json!({"objectId":object}))
            .await;
        action
    }
}

fn result(mut reply: Value) -> Result<Value> {
    if let Some(exception) = reply.get("exceptionDetails") {
        bail!(
            "Chrome JavaScript: {}",
            exception["exception"]["description"]
                .as_str()
                .or_else(|| exception["text"].as_str())
                .unwrap_or("exception")
        );
    }
    let result = &mut reply["result"];
    if result["type"] == "undefined" {
        return Ok(Value::Null);
    }
    ensure!(
        result.get("value").is_some(),
        "Chrome result is not JSON serializable"
    );
    Ok(result["value"].take())
}

const INPUT: &str = r#"function(text) {
    if (!(this instanceof HTMLElement) || !this.isConnected || this.matches(':disabled,[aria-disabled=true]'))
        throw Error('Element is detached, disabled or not an HTML control');
    this.scrollIntoView({block:'center', inline:'center', behavior:'instant'});
    const box = this.getBoundingClientRect();
    const hit = this.getRootNode().elementFromPoint(box.x + box.width/2, box.y + box.height/2);
    if (!this.checkVisibility({checkOpacity:true, checkVisibilityCSS:true}) || !this.contains(hit))
        throw Error('Element is hidden or covered');
    if (text === null) {
        this.click();
        return {clicked:true};
    }
    if (!(this.isContentEditable || this.matches('input,textarea')) || this.readOnly)
        throw Error('Not an editable control');
    this.focus();
    if (!this.isConnected || this.getRootNode().activeElement !== this || !document.execCommand('insertText', false, text))
        throw Error('Could not insert text at the requested element');
    return {inserted:true};
}"#;
