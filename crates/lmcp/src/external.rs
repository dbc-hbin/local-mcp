mod registry;

use std::{
    collections::{HashMap, HashSet},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::future::join_all;
use rmcp::{
    ClientCacheConfig, RoleClient, ServiceExt,
    model::{CallToolRequestParams, JsonObject, PaginatedRequestParams, Tool},
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, watch},
    task::spawn_blocking,
};

pub(crate) use registry::{Command, manage};
use registry::{Endpoint, Server};

const MAX_MESSAGE: usize = 32 * 1024 * 1024;
type Client = RunningService<RoleClient, ()>;
type Slot = Arc<Mutex<Option<Client>>>;

#[derive(Default, Clone)]
pub(crate) struct Manager {
    sessions: Arc<Mutex<HashMap<i64, Slot>>>,
    stopped: watch::Sender<bool>,
}

#[derive(Deserialize)]
#[serde(
    tag = "method",
    content = "args",
    rename_all = "lowercase",
    deny_unknown_fields
)]
enum Request {
    List {},
    Search {
        query: String,
    },
    Describe {
        server: String,
        tool: String,
    },
    Refresh {
        server: String,
    },
    Call {
        server: String,
        tool: String,
        arguments: JsonObject,
    },
}

pub(crate) fn catalog() -> Value {
    let method = |description: &str, read_only: bool, properties: Value| {
        let required = properties.as_object().unwrap().keys().collect::<Vec<_>>();
        json!({"description":description,"readOnly":read_only,"inputSchema":{
            "type":"object", "properties":properties, "required":required, "additionalProperties":false
        }})
    };
    let string = json!({"type":"string"});
    json!({
        "list":method("List registered MCP servers and cached tools offline.", true, json!({})),
        "search":method("Search cached servers, tool names and descriptions offline.", true, json!({"query":string})),
        "describe":method("Read a cached MCP tool definition offline.", true, json!({"server":string,"tool":string})),
        "refresh":method("Connect to a registered server and replace its cached tool definitions.", false, json!({"server":string})),
        "call":method("Call mcp.<server>.<tool>(arguments) once. Returns the MCP result, including isError.", false, json!({"server":string,"tool":string,"arguments":{"type":"object"}}))
    })
}

impl Manager {
    pub(crate) async fn invoke(&self, method: &str, args: Value) -> Result<Value> {
        let mut request = json!({"method":method});
        request["args"] = args;
        let request = serde_json::from_value(request)?;
        let (name, call) = match request {
            Request::List {} => return search(String::new()).await,
            Request::Search { query } => return search(query).await,
            Request::Describe { server, tool } => {
                return spawn_blocking(move || {
                    let tools = registry::get(&server)?
                        .tools
                        .context("no cached catalog; use mcp.refresh")?;
                    let found = tools
                        .iter()
                        .find(|t| t.name == tool)
                        .context("unknown cached MCP tool")?;
                    Ok(serde_json::to_value(found)?)
                })
                .await?;
            }
            Request::Refresh { server } => (server, None),
            Request::Call {
                server,
                tool,
                arguments,
            } => (server, Some((tool, arguments))),
        };
        let mut stop = self.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stop.wait_for(|v| *v) => bail!("external MCP shutting down"),
            result = self.live(name, call) => result,
        }
    }

    async fn live(&self, name: String, call: Option<(String, JsonObject)>) -> Result<Value> {
        let (generation, slot) = {
            let mut sessions = self.sessions.lock().await;
            let registrations = spawn_blocking(registry::registrations).await??;
            sessions.retain(|id, _| registrations.values().any(|live| live == id));
            let generation = *registrations.get(&name).context("unknown MCP server")?;
            (generation, sessions.entry(generation).or_default().clone())
        };
        // Only initialization and catalog checks serialize. Other servers and in-flight
        // requests on the same peer do not wait for a tool to finish.
        let mut session = slot.lock().await;
        let server = spawn_blocking(move || -> Result<_> {
            let server = registry::get(&name)?;
            ensure!(server.generation == generation, "MCP registration changed");
            server.endpoint.validate()?;
            Ok(server)
        })
        .await??;
        if session.as_ref().is_none_or(Client::is_closed) {
            *session = Some(connect(&server.endpoint).await?);
        }
        let peer = session.as_ref().unwrap().peer().clone();
        let tools = match discover(&peer).await {
            Ok(tools) => tools,
            Err(error) => {
                *session = None;
                return Err(error);
            }
        };
        let Some((name, arguments)) = call else {
            return spawn_blocking(move || {
                registry::confirm(generation, Some(&tools))?;
                Ok(registry::summaries(
                    vec![Server {
                        tools: Some(tools),
                        ..server
                    }],
                    "",
                ))
            })
            .await?;
        };
        let params = spawn_blocking(move || validate(server, tools, name, arguments)).await??;
        drop(session);
        // Peer::call_tool is single-shot; the higher-level client can drive follow-up rounds.
        let result = peer
            .call_tool(params)
            .await
            .map_err(|_| anyhow!("MCP call failed; outcome uncertain, not retried"))?;
        spawn_blocking(move || Ok(serde_json::to_value(result)?)).await?
    }

    pub(crate) async fn shutdown(&self) {
        self.stopped.send_replace(true);
        let sessions = std::mem::take(&mut *self.sessions.lock().await);
        join_all(sessions.into_values().map(|slot| async move {
            if let Some(mut client) = slot.lock().await.take() {
                // rmcp gives stdio children three seconds to exit. A remote HTTP
                // server must not be able to block daemon shutdown indefinitely.
                match client.close_with_timeout(Duration::from_secs(4)).await {
                    Ok(Some(_)) => (),
                    Ok(None) => eprintln!("lmcp: external MCP shutdown timed out"),
                    Err(_) => eprintln!("lmcp: external MCP shutdown failed"),
                }
            }
        }))
        .await;
    }
}

async fn search(query: String) -> Result<Value> {
    spawn_blocking(move || Ok(registry::summaries(registry::load(None)?, &query))).await?
}

async fn connect(endpoint: &Endpoint) -> Result<Client> {
    let client = match endpoint {
        Endpoint::Stdio { program, args, cwd } => {
            let mut command = tokio::process::Command::new(program);
            command
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .kill_on_drop(true);
            let (child, _) = TokioChildProcess::builder(command)
                .stderr(Stdio::null())
                .max_line_length(MAX_MESSAGE)
                .spawn()?;
            ().serve(child).await
        }
        Endpoint::Http { url } => {
            let http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .build()?;
            let config = StreamableHttpClientTransportConfig::with_uri(url.clone())
                .reinit_on_expired_session(false)
                .max_json_response_size(MAX_MESSAGE)
                .max_sse_event_size(MAX_MESSAGE);
            ().serve(StreamableHttpClientTransport::with_client(http, config))
                .await
        }
    }
    .map_err(|_| anyhow!("external MCP initialization failed"))?;
    client
        .set_response_cache_config(ClientCacheConfig::disabled())
        .await;
    Ok(client)
}

async fn discover(peer: &rmcp::Peer<RoleClient>) -> Result<Vec<Tool>> {
    let mut tools = Vec::new();
    let mut cursor = None;
    let mut remaining = MAX_MESSAGE;
    for _ in 0..128 {
        let params = PaginatedRequestParams::default().with_cursor(cursor);
        let page = peer
            .list_tools(Some(params))
            .await
            .map_err(|_| anyhow!("MCP discovery failed"))?;
        remaining = remaining
            .checked_sub(serde_json::to_vec(&page.tools)?.len())
            .context("MCP catalog too large")?;
        tools.extend(page.tools);
        cursor = page.next_cursor;
        if cursor.is_none() {
            let mut names = HashSet::<&str>::new();
            ensure!(
                tools
                    .iter()
                    .all(|t| !t.name.is_empty() && names.insert(t.name.as_ref())),
                "invalid or duplicate MCP tool name"
            );
            return Ok(tools);
        }
    }
    bail!("MCP catalog exceeded pagination limit")
}

fn validate(
    server: Server,
    tools: Vec<Tool>,
    name: String,
    arguments: JsonObject,
) -> Result<CallToolRequestParams> {
    if server.tools.is_none() {
        registry::confirm(server.generation, Some(&tools))?;
    }
    let actual = tools
        .iter()
        .find(|t| t.name == name)
        .context("MCP tool not advertised; use mcp.refresh")?;
    if let Some(previous) = server.tools {
        let cached = previous
            .iter()
            .find(|t| t.name == name)
            .context("new MCP tool; use mcp.refresh first")?;
        ensure!(
            actual.input_schema == cached.input_schema
                && actual.output_schema == cached.output_schema,
            "MCP schema changed; use mcp.refresh and inspect before calling"
        );
    }
    // jsonschema is built without file/HTTP retrieval; only self-contained schemas can validate.
    let schema = Value::Object((*actual.input_schema).clone());
    let validator = jsonschema::validator_for(&schema)
        .map_err(|_| anyhow!("invalid or unsupported MCP input schema"))?;
    let instance = Value::Object(arguments);
    if let Err(error) = validator.validate(&instance) {
        bail!(
            "invalid MCP arguments at {} (schema {})",
            error.instance_path(),
            error.schema_path()
        );
    }
    registry::confirm(server.generation, None)?;
    let Value::Object(arguments) = instance else {
        unreachable!()
    };
    Ok(CallToolRequestParams::new(name).with_arguments(arguments))
}
