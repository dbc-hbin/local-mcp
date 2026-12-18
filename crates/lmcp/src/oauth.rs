mod protocol;
mod store;

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use url::Url;

const SCOPE: &str = "mcp";
const RIGHTS: &str = "exec_read and exec under live workspace permissions, including shared work, files and any enabled shell, desktop, browser or external tools";

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Set the fixed public origin. Preserve Host at your HTTPS proxy. Restart to bind.
    Configure {
        #[arg(long)]
        origin: String,
        #[arg(long, default_value = "127.0.0.1:8765")]
        listen: SocketAddr,
        /// For isolated HTTP tests only: origin must exactly match the loopback listener.
        #[arg(long)]
        allow_loopback_http: bool,
    },
    /// Revoke all clients and disable the listener. Restart to close the socket.
    Disable,
    /// Show configuration, unverified registrations and authorization requests.
    List,
    /// Approve both exec_read and exec for a request matched to your browser and trusted redirect.
    Approve { id: String },
    /// Deny a pending browser request.
    Reject { id: String },
    /// Delete this registration and invalidate all its requests, codes and tokens.
    Revoke { client_id: String },
}

struct Config {
    origin: String,
    listen: SocketAddr,
    host: String,
    resource: String,
    generation: String,
}

type Server = Arc<Config>;

fn valid_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            domain.len() <= 253
                && domain.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        }
        Some(_) => true,
        None => false,
    }
}

impl Config {
    fn new(
        origin: String,
        listen: SocketAddr,
        allow_http: bool,
        generation: String,
    ) -> Result<Self> {
        ensure!(
            listen.ip().is_loopback() && listen.port() != 0,
            "use a fixed loopback listen address"
        );
        let url = Url::parse(&origin)?;
        let canonical = url.origin().ascii_serialization();
        ensure!(
            (origin == canonical || origin == format!("{canonical}/"))
                && ((url.scheme() == "https" && !allow_http)
                    || (allow_http && canonical == format!("http://{listen}")))
                && valid_host(&url)
                && url.port() != Some(0),
            "use a canonical fixed HTTPS origin without path, or explicitly allow the exact loopback HTTP listener"
        );
        Ok(Self {
            host: url[url::Position::BeforeHost..url::Position::AfterPort].to_string(),
            resource: format!("{canonical}/mcp"),
            origin: canonical,
            listen,
            generation,
        })
    }
}

fn random() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn digest(input: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}

pub(crate) async fn manage(command: Command) -> Result<Value> {
    tokio::task::spawn_blocking(move || store::manage(command)).await?
}

pub(crate) async fn start(
    engine: crate::runtime::Engine,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Option<JoinHandle<Result<()>>>> {
    let Some(config) = tokio::task::spawn_blocking(store::load).await?? else {
        return Ok(None);
    };
    let server = Arc::new(config);
    let listener = TcpListener::bind(server.listen).await?;
    let protected = crate::mcp::http(engine, "gemini".into(), &server.origin)
        .layer(middleware::from_fn_with_state(server.clone(), authenticate));
    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata),
        )
        .route("/register", post(protocol::register))
        .route("/authorize", get(protocol::authorize))
        .route(
            "/consent.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("oauth/consent.css"),
                )
            }),
        )
        .route("/continue", post(protocol::resume))
        .route("/token", post(protocol::token))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(server.clone())
        .merge(protected)
        .layer(middleware::from_fn_with_state(server, boundary));
    Ok(Some(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.wait_for(|stop| *stop).await;
            })
            .await?;
        Ok(())
    })))
}

async fn resource_metadata(State(s): State<Server>) -> Json<Value> {
    Json(
        json!({"resource":s.resource,"authorization_servers":[s.origin],
        "bearer_methods_supported":["header"],"scopes_supported":[SCOPE]}),
    )
}

async fn server_metadata(State(s): State<Server>) -> Json<Value> {
    Json(
        json!({"issuer":s.origin,"authorization_endpoint":format!("{}/authorize",s.origin),
        "token_endpoint":format!("{}/token",s.origin),"registration_endpoint":format!("{}/register",s.origin),
        "response_types_supported":["code"],"response_modes_supported":["query"],
        "grant_types_supported":["authorization_code","refresh_token"],
        "token_endpoint_auth_methods_supported":["none"],"code_challenge_methods_supported":["S256"],
        "scopes_supported":[SCOPE]}),
    )
}

fn single(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

async fn boundary(State(s): State<Server>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if !single(headers, header::HOST).is_some_and(|h| h.eq_ignore_ascii_case(&s.host))
        || req
            .uri()
            .authority()
            .is_some_and(|a| !a.as_str().eq_ignore_ascii_case(&s.host))
        || (headers.contains_key(header::ORIGIN)
            && single(headers, header::ORIGIN) != Some(s.origin.as_str()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    response
}

async fn authenticate(State(s): State<Server>, mut req: Request, next: Next) -> Response {
    let bearer = single(req.headers(), header::AUTHORIZATION)
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && token.len() == 43)
        .map(|(_, token)| digest(token));
    let challenge = || {
        let value = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"{SCOPE}\"",
            s.origin
        );
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, value)],
        )
            .into_response()
    };
    let Some(hash) = bearer else {
        return challenge();
    };
    match store::run(s.clone(), move |db| {
        Ok(db.query_row("SELECT id FROM grants WHERE access=? AND access_until>unixepoch() AND expires>unixepoch()", [hash], |r| r.get::<_,String>(0)).optional()?)
    }).await {
        Ok(Some(grant)) => {
            req.headers_mut().remove(header::AUTHORIZATION);
            req.extensions_mut().insert(crate::mcp::Inbox::oauth(grant));
            next.run(req).await
        }
        Ok(None) => challenge(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn exchange(
    s: Server,
    f: impl FnOnce(&Transaction<'_>) -> Result<Response> + Send + 'static,
) -> Response {
    match store::run(s, f).await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"temporarily_unavailable"})),
        )
            .into_response(),
    }
}
