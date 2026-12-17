//! Lazy browser actor. All calls and CDP events share one ordered connection.
mod cdp;
mod config;
mod page;

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{process::Child, sync::Mutex, time::timeout};
use url::Url;

use cdp::Cdp;
pub(crate) use config::{Command, manage};

#[derive(Deserialize)]
#[serde(
    tag = "method",
    content = "args",
    rename_all = "lowercase",
    deny_unknown_fields
)]
enum Action {
    Tabs {},
    Open {
        target: Option<String>,
        url: Option<String>,
    },
    Snapshot {
        tab: String,
    },
    Navigate {
        tab: String,
        url: String,
    },
    Click {
        tab: String,
        r#ref: String,
    },
    Type {
        tab: String,
        r#ref: String,
        text: String,
    },
    Evaluate {
        tab: String,
        expression: String,
    },
    Screenshot {
        tab: String,
    },
    Close {
        tab: String,
    },
}

fn check_url(value: &str) -> Result<()> {
    let url = Url::parse(value)?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && (matches!(url.scheme(), "http" | "https" | "data") || value == "about:blank"),
        "expected HTTP(S), data: or about:blank without credentials"
    );
    Ok(())
}

#[derive(Clone, Default)]
pub(crate) struct Manager(Arc<Mutex<Option<Browser>>>);

struct Browser {
    generation: String,
    cdp: Cdp,
    child: Option<Child>,
}

impl Manager {
    pub(crate) async fn invoke(&self, method: &str, args: Value) -> Result<Value> {
        ensure!(args.is_object(), "browser arguments must be an object");
        // An explicitly unresolved target must not deserialize as a request for a new tab.
        if method == "open" {
            for key in ["target", "url"] {
                if let Some(value) = args.get(key) {
                    ensure!(
                        value.as_str().is_some_and(|s| !s.is_empty()),
                        "open requires a non-empty {key} when supplied"
                    );
                }
            }
        }
        let action: Action = serde_json::from_value(json!({"method":method,"args":args}))?;
        match &action {
            Action::Open {
                target: Some(_),
                url: Some(_),
            } => bail!("borrow a target without passing a URL"),
            Action::Open { url: Some(url), .. } | Action::Navigate { url, .. } => check_url(url)?,
            _ => (),
        }
        let mut actor = self.0.lock().await;
        let config = config::load().await?;
        if actor.as_ref().is_some_and(|browser| {
            browser.cdp.broken
                || config
                    .as_ref()
                    .is_none_or(|c| c.generation != browser.generation)
        }) && let Some(old) = actor.take()
        {
            old.stop().await;
        }
        let config = config.context("browser not configured; use lmcp browser connect")?;
        if actor.is_none() {
            ensure!(
                matches!(action, Action::Tabs {} | Action::Open { .. }),
                "stale or unknown browser tab"
            );
            let (endpoint, child) = config.start().await?;
            let cdp = Cdp::connect(endpoint).await?;
            *actor = Some(Browser {
                generation: config.generation,
                cdp,
                child,
            });
        }
        actor
            .as_mut()
            .context("browser disconnected")?
            .cdp
            .perform(action)
            .await
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(browser) = self.0.lock().await.take() {
            browser.stop().await;
        }
    }
}

impl Browser {
    async fn stop(mut self) {
        // Never send Browser.close to an approved existing browser. Disconnecting
        // the socket releases borrowed sessions even if the last command timed out.
        let _ = timeout(Duration::from_secs(2), async {
            if let Some(child) = &mut self.child {
                let _ = self.cdp.call(None, "Browser.close", json!({})).await;
                let _ = child.wait().await;
            } else {
                let owned: Vec<_> = self
                    .cdp
                    .tabs
                    .iter()
                    .filter(|(_, tab)| tab.owned)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in owned {
                    let _ = self.cdp.close(&id).await;
                }
            }
        })
        .await;
    }
}

impl Cdp {
    async fn info(&mut self, target: &str) -> Result<Value> {
        let info = self
            .call(None, "Target.getTargetInfo", json!({"targetId":target}))
            .await?["targetInfo"]
            .take();
        ensure!(
            info["targetId"] == target && info["type"] == "page" && info["subtype"].is_null(),
            "expected an exact active page target"
        );
        check_url(info["url"].as_str().context("missing Chrome page URL")?)?;
        Ok(self.describe(&info))
    }

    fn describe(&self, info: &Value) -> Value {
        let mut result = json!({"target":info["targetId"],"url":info["url"],"title":info["title"],"owned":false});
        if let Some((id, tab)) = self
            .tabs
            .iter()
            .find(|(_, tab)| info["targetId"] == tab.target)
        {
            result["tab"] = json!(id);
            result["owned"] = json!(tab.owned);
        }
        result
    }

    async fn perform(&mut self, action: Action) -> Result<Value> {
        let id = match &action {
            Action::Tabs {} => {
                let reply = self.call(None, "Target.getTargets", json!({})).await?;
                let targets = reply["targetInfos"]
                    .as_array()
                    .context("missing Chrome targets")?;
                return Ok(Value::Array(
                    targets
                        .iter()
                        .filter(|t| t["type"] == "page" && t["subtype"].is_null())
                        .map(|info| self.describe(info))
                        .collect(),
                ));
            }
            Action::Open { target, url } => {
                let owned = target.is_none();
                let target = if let Some(target) = target {
                    self.info(target).await?;
                    target.clone()
                } else {
                    self.call(None, "Target.createTarget", json!({"url":"about:blank"}))
                        .await?["targetId"]
                        .as_str()
                        .context("missing new target ID")?
                        .to_owned()
                };
                let id = self.attach(target.clone(), owned).await?;
                if let Some(url) = url {
                    self.navigate(&id, url).await?;
                }
                return self.info(&target).await;
            }
            Action::Close { tab } => return self.close(tab).await,
            Action::Snapshot { tab }
            | Action::Navigate { tab, .. }
            | Action::Click { tab, .. }
            | Action::Type { tab, .. }
            | Action::Evaluate { tab, .. }
            | Action::Screenshot { tab } => tab,
        };
        let target = self.tab(id)?.target.clone();
        let info = self.info(&target).await?;
        self.tab(id)?;
        match &action {
            Action::Snapshot { .. } => self.snapshot(id, info).await,
            Action::Navigate { url, .. } => {
                self.navigate(id, url).await?;
                self.info(&target).await
            }
            Action::Click { r#ref, .. } => self.input(id, r#ref, None).await,
            Action::Type { r#ref, text, .. } => self.input(id, r#ref, Some(text)).await,
            Action::Evaluate { expression, .. } => self.evaluate(id, expression).await,
            Action::Screenshot { .. } => {
                let reply = self
                    .page(id, "Page.captureScreenshot", json!({"format":"png"}))
                    .await?;
                Ok(
                    json!({"data":reply["data"].as_str().context("missing Chrome screenshot")?,"mimeType":"image/png"}),
                )
            }
            _ => unreachable!(),
        }
    }
}

pub(crate) fn catalog() -> Value {
    let mut catalog = json!({});
    let mut add = |method: &str, description: &str, fields: &[&str]| {
        let mut properties = json!({});
        for field in fields {
            properties[*field] = json!({"type":"string"});
        }
        let mut schema = json!({"type":"object","additionalProperties":false,"properties":properties,"required":fields});
        if method == "open" {
            schema["required"] = json!([]);
            schema["not"] = json!({"required":["target","url"]});
        }
        catalog[method] = json!({"description":description,"inputSchema":schema,"readOnly":false});
    };
    add(
        "tabs",
        "List Chrome page targets and attached tab handles in the configured browser.",
        &[],
    );
    add(
        "open",
        "Open a new tab (optional url), or borrow an exact target from tabs without navigating. Returns {tab,target,url,title,owned}.",
        &["url", "target"],
    );
    add(
        "snapshot",
        "Read main-frame accessibility nodes with zero-based parent indices. Refs require this tab and latest snapshot; navigation invalidates them.",
        &["tab"],
    );
    add(
        "navigate",
        "Navigate this exact tab to HTTP(S), data: or about:blank and await DOMContentLoaded.",
        &["tab", "url"],
    );
    add(
        "click",
        "Click a visible element by snapshot ref.",
        &["tab", "ref"],
    );
    add(
        "type",
        "Insert text into an editable element by snapshot ref.",
        &["tab", "ref", "text"],
    );
    add(
        "evaluate",
        "Evaluate a JavaScript expression in this tab; await a JSON-serializable result.",
        &["tab", "expression"],
    );
    add(
        "screenshot",
        "Capture the tab viewport as {mimeType,data} with base64 PNG bytes.",
        &["tab"],
    );
    add(
        "close",
        "Close an owned tab or detach from a borrowed target without closing it.",
        &["tab"],
    );
    catalog
}
