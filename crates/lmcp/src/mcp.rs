use crate::runtime::{Emission, Engine};
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars,
    service::QuitReason,
    tool, tool_handler, tool_router,
};
use serde::Deserialize;
use tokio::net::UnixStream;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Cell {
    code: String,
}

struct Session {
    engine: Engine,
    connection: String,
}

#[tool_router]
impl Session {
    #[tool(
        description = "Read-only JavaScript. Discover with searchTools(query), describeTool(name), describeNamespace(name). Await tool.read({path}), tool.grep({pattern,path}), tool.glob({path}). Search returns hits and next_cursor; page via {cursor}. Read proc:// or proc://ID for non-consuming job snapshots, operation://ID for execution status. Emit text(value) or image(await tool.read({path})). Use load(key). yield_control() hands off remaining output to exec.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn exec_read(&self, Parameters(cell): Parameters<Cell>) -> CallToolResult {
        self.run(true, cell).await
    }

    #[tool(
        description = "JavaScript with exec_read tools. Discover optional browser, computer, mcp and tool.todo via searchTools(query) and describeTool(name). For retryable effects put // operation_id: UNIQUE_ID on line 1 and reuse the exact code on retries. Await tool.write({path,content}), tool.edit({path,oldText,newText}) or tool.edit({path,edits}), tool.apply_patch({input}). If enabled, tool.bash({command,workdir?,pty?,background?,name?,ready?,timeout?,yield_time_ms?}) returns id and status; tool.wait({id,yield_time_ms?}) collects output. Write proc://ID for exact stdin, proc://ID/kill with empty content to cancel. Emit text(value), image(value), audio(value). Use store(key,value), load(key). yield_control() returns a cell_id; collect once with text(await wait(cell_id)).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn exec(&self, Parameters(cell): Parameters<Cell>) -> CallToolResult {
        self.run(false, cell).await
    }

    async fn run(&self, read_only: bool, cell: Cell) -> CallToolResult {
        match self
            .engine
            .run(read_only, cell.code, &self.connection)
            .await
        {
            Ok(output) => CallToolResult::success(
                output
                    .into_iter()
                    .map(|item| match item {
                        Emission::Text(text) => ContentBlock::text(text),
                        Emission::Image { mime, data } => ContentBlock::image(data, mime),
                        Emission::Audio { mime, data } => ContentBlock::audio(data, mime),
                    })
                    .collect(),
            ),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        }
    }
}

#[tool_handler(name = "local-mcp")]
impl ServerHandler for Session {}

pub(crate) fn http(engine: Engine, connection: String, origin: &str) -> axum::Router {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_allowed_origins([origin])
        .with_allowed_hosts([origin.split_once("://").expect("validated public origin").1])
        .with_max_request_body_bytes(8 * 1024 * 1024);
    let service: StreamableHttpService<Session, LocalSessionManager> = StreamableHttpService::new(
        move || {
            Ok(Session {
                engine: engine.clone(),
                connection: connection.clone(),
            })
        },
        Default::default(),
        config,
    );
    axum::Router::new().route_service("/mcp", service)
}

pub(crate) async fn serve(
    stream: UnixStream,
    engine: Engine,
    connection: String,
) -> anyhow::Result<()> {
    let service = Session { engine, connection }.serve(stream).await?;
    if let QuitReason::JoinError(error) = service.waiting().await? {
        return Err(error.into());
    }
    Ok(())
}
