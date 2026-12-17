//! One serialized, flattened CDP connection. Session IDs are opaque tab handles.
use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use url::Url;

pub(super) struct Tab {
    pub target: String,
    pub owned: bool,
    pub refs: HashMap<String, i64>,
    pub revision: u64,
    pub frame: Option<String>,
    loaded: Option<String>,
}

impl Tab {
    fn invalidate(&mut self) {
        self.refs.clear();
        self.revision += 1;
    }
}

pub(super) struct Cdp {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    sequence: u64,
    pub tabs: HashMap<String, Tab>,
    pub broken: bool,
}

impl Cdp {
    pub async fn connect(endpoint: Url) -> Result<Self> {
        let (socket, _) = connect_async(endpoint.as_str()).await.map_err(|_| {
            anyhow::anyhow!("Chrome CDP connection failed; check endpoint and approval")
        })?;
        Ok(Self {
            socket,
            sequence: 0,
            tabs: HashMap::new(),
            broken: false,
        })
    }

    pub fn tab(&self, id: &str) -> Result<&Tab> {
        self.tabs.get(id).context("stale or unknown browser tab")
    }

    pub async fn attach(&mut self, target: String, owned: bool) -> Result<String> {
        ensure!(
            !self.tabs.values().any(|tab| tab.target == target),
            "target already attached; use its tab handle"
        );
        let reply = self
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
            )
            .await?;
        let id = reply["sessionId"]
            .as_str()
            .context("missing Chrome session ID")?
            .to_owned();
        self.tabs.insert(
            id.clone(),
            Tab {
                target,
                owned,
                revision: 0,
                refs: HashMap::new(),
                frame: None,
                loaded: None,
            },
        );
        self.page(&id, "Page.enable", json!({})).await?;
        let frame = self.page(&id, "Page.getFrameTree", json!({})).await?;
        let main_frame = frame["frameTree"]["frame"]["id"]
            .as_str()
            .context("missing main frame")?;
        self.tabs.get_mut(&id).context("stale browser tab")?.frame = Some(main_frame.to_owned());
        self.page(
            &id,
            "Page.setLifecycleEventsEnabled",
            json!({"enabled":true}),
        )
        .await?;
        Ok(id)
    }

    pub async fn close(&mut self, id: &str) -> Result<Value> {
        let tab = self.tab(id)?;
        let owned = tab.owned;
        if owned {
            let args = json!({"targetId":tab.target});
            let result = self.call(None, "Target.closeTarget", args).await?;
            ensure!(result["success"] == true, "Chrome did not close the target");
        } else {
            self.call(None, "Target.detachFromTarget", json!({"sessionId":id}))
                .await?;
        }
        self.tabs.remove(id);
        Ok(json!({"closed":owned,"detached":!owned}))
    }

    pub async fn navigate(&mut self, id: &str, url: &str) -> Result<()> {
        self.tabs
            .get_mut(id)
            .context("stale browser tab")?
            .invalidate();
        let reply = self.page(id, "Page.navigate", json!({"url":url})).await?;
        if let Some(message) = reply["errorText"].as_str() {
            bail!("Chrome navigation failed: {message}");
        }
        ensure!(
            reply["isDownload"] != true,
            "navigation initiated a download"
        );
        if let Some(loader) = reply["loaderId"].as_str() {
            while self.tab(id)?.loaded.as_deref() != Some(loader) {
                self.receive().await?;
            }
        }
        Ok(())
    }

    pub async fn page(&mut self, id: &str, method: &str, args: Value) -> Result<Value> {
        self.tab(id)?;
        self.call(Some(id), method, args).await
    }

    pub async fn call(&mut self, id: Option<&str>, method: &str, args: Value) -> Result<Value> {
        ensure!(!self.broken, "Chrome connection lost");
        self.sequence += 1;
        let mut message = json!({"id":self.sequence,"method":method,"params":args});
        if let Some(id) = id {
            message["sessionId"] = json!(id);
        }
        self.broken = true;
        self.socket
            .send(Message::Text(message.to_string().into()))
            .await
            .context("Chrome send failed")?;
        self.broken = false;
        loop {
            let mut reply = self.receive().await?;
            if let Some(id) = id {
                self.tab(id)?;
            }
            // A cancelled invocation may still receive its own late response.
            if reply["id"] != self.sequence {
                continue;
            }
            if let Some(error) = reply.get("error") {
                bail!(
                    "Chrome {method}: {}",
                    error["message"].as_str().unwrap_or("protocol error")
                );
            }
            ensure!(
                reply["sessionId"].as_str() == id && reply["result"].is_object(),
                "invalid Chrome response"
            );
            return Ok(reply["result"].take());
        }
    }

    async fn receive(&mut self) -> Result<Value> {
        loop {
            let data = match self.socket.next().await {
                Some(Ok(Message::Text(data))) => data,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => {
                    self.broken = true;
                    bail!("Chrome connection lost; outcome may be unknown")
                }
            };
            let msg: Value = serde_json::from_str(&data)?;
            let method = msg["method"].as_str();
            let params = &msg["params"];
            if method == Some("Target.detachedFromTarget")
                && let Some(id) = params["sessionId"].as_str()
            {
                self.tabs.remove(id);
            }
            if let Some(id) = msg["sessionId"].as_str()
                && let Some(tab) = self.tabs.get_mut(id)
            {
                match method {
                    Some("Page.frameNavigated") if params["frame"]["parentId"].is_null() => {
                        tab.frame = params["frame"]["id"].as_str().map(str::to_owned);
                        tab.invalidate();
                    }
                    Some("Page.navigatedWithinDocument" | "Page.frameDetached")
                        if params["frameId"].as_str() == tab.frame.as_deref() =>
                    {
                        tab.invalidate()
                    }
                    Some("Page.lifecycleEvent")
                        if params["name"] == "DOMContentLoaded"
                            && params["frameId"].as_str() == tab.frame.as_deref() =>
                    {
                        tab.loaded = params["loaderId"].as_str().map(str::to_owned);
                    }
                    Some("Inspector.detached" | "Inspector.targetCrashed") => {
                        self.tabs.remove(id);
                    }
                    _ => (),
                }
            }
            return Ok(msg);
        }
    }
}
