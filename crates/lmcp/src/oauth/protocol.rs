use super::{RIGHTS, SCOPE, Server, digest, exchange, random, store};
use anyhow::Result;
use axum::{
    Form, Json,
    extract::{
        Query, State,
        rejection::{FormRejection, JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::json;
use url::Url;
use uuid::Uuid;

fn invalid(error: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":error}))).into_response()
}

fn valid_redirect(raw: &str, local: bool) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    raw.len() <= 2048
        && raw == url.as_str()
        && !raw.contains('*')
        && super::valid_host(&url)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.port() != Some(0)
        && (url.scheme() == "https" || (local && loopback && url.scheme() == "http"))
        && !url
            .query_pairs()
            .any(|(key, _)| matches!(key.as_ref(), "code" | "error" | "state" | "iss"))
}

#[derive(Deserialize)]
pub(super) struct Registration {
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
    response_types: Option<Vec<String>>,
    grant_types: Option<Vec<String>>,
    scope: Option<String>,
}

pub(super) async fn register(
    State(s): State<Server>,
    body: Result<Json<Registration>, JsonRejection>,
) -> Response {
    let Ok(Json(reg)) = body else {
        return invalid("invalid_client_metadata");
    };
    if !(1..=8).contains(&reg.redirect_uris.len())
        || !reg
            .redirect_uris
            .iter()
            .all(|r| valid_redirect(r, s.origin.starts_with("http://")))
    {
        return invalid("invalid_redirect_uri");
    }
    let name = reg
        .client_name
        .unwrap_or_else(|| "Unnamed public client".into());
    let grants = reg
        .grant_types
        .unwrap_or_else(|| vec!["authorization_code".into(), "refresh_token".into()]);
    let refresh = grants.iter().any(|g| g == "refresh_token");
    if name.len() > 128
        || name.chars().any(char::is_control)
        || reg
            .token_endpoint_auth_method
            .as_deref()
            .is_some_and(|m| m != "none")
        || reg.response_types.is_some_and(|r| r != ["code"])
        || reg.scope.as_deref().is_some_and(|scope| scope != SCOPE)
        || !grants.iter().any(|g| g == "authorization_code")
        || grants.len() != 1 + usize::from(refresh)
    {
        return invalid("invalid_client_metadata");
    }
    exchange(s,move |tx| {
        store::prune(tx)?;
        let id=Uuid::new_v4().to_string();
        if tx.execute("INSERT INTO clients(id,name,redirects,refresh_allowed) SELECT ?,?,?,? WHERE (SELECT count(*) FROM clients)<512",
            params![id,name,serde_json::to_string(&reg.redirect_uris)?,refresh])?==0 {
            return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
        }
        Ok((StatusCode::CREATED,Json(json!({"client_id":id,"client_name":name,"redirect_uris":reg.redirect_uris,
            "grant_types":grants,"response_types":["code"],"token_endpoint_auth_method":"none","scope":SCOPE}))).into_response())
    }).await
}

#[derive(Deserialize)]
pub(super) struct Authorization {
    client_id: String,
    redirect_uri: String,
    response_type: String,
    response_mode: Option<String>,
    code_challenge: String,
    code_challenge_method: String,
    resource: String,
    scope: Option<String>,
    state: Option<String>,
}

pub(super) async fn authorize(
    State(s): State<Server>,
    query: Result<Query<Authorization>, QueryRejection>,
) -> Response {
    let Ok(Query(a)) = query else {
        return invalid("invalid_request");
    };
    if a.resource != s.resource {
        return invalid("invalid_target");
    }
    if a.scope.as_deref().is_some_and(|scope| scope != SCOPE) {
        return invalid("invalid_scope");
    }
    if a.response_type != "code"
        || a.response_mode.as_deref().is_some_and(|v| v != "query")
        || a.code_challenge_method != "S256"
        || a.code_challenge.len() != 43
        || URL_SAFE_NO_PAD.decode(&a.code_challenge).is_err()
        || a.state
            .as_ref()
            .is_some_and(|v| v.len() > 2048 || v.chars().any(char::is_control))
    {
        return invalid("invalid_request");
    }
    exchange(s, move |tx| {
        store::prune(tx)?;
        let redirects: Option<String> = tx
            .query_row(
                "SELECT redirects FROM clients WHERE id=?",
                [&a.client_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(redirects) = redirects else {
            return Ok(invalid("invalid_client"));
        };
        if !serde_json::from_str::<Vec<String>>(&redirects)?.contains(&a.redirect_uri) {
            return Ok(invalid("invalid_request"));
        }
        let id = Uuid::new_v4().to_string();
        // Only the browser receives the continuation capability. Bind its state
        // to the ticket hash instead of persisting arbitrary client state.
        let ticket = format!(
            "{}.{}",
            random(),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&a.state)?)
        );
        if tx.execute(
            "INSERT INTO grants(id,client,redirect,challenge,ticket,expires)
            SELECT ?,?,?,?,?,unixepoch()+600 WHERE (SELECT count(*) FROM grants)<1024",
            params![
                id,
                a.client_id,
                a.redirect_uri,
                a.code_challenge,
                digest(&ticket)
            ],
        )? == 0
        {
            return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
        }
        Ok(page(&id, &ticket, &a.redirect_uri))
    })
    .await
}

fn page(id: &str, ticket: &str, redirect: &str) -> Response {
    let redirect = redirect
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Html(format!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Local MCP authorization</title>
    <link rel="stylesheet" href="/consent.css"><main>
    <h1>Local MCP authorization</h1><p>Scope: {SCOPE} — {RIGHTS}. Access may be renewed for up to 30 days.</p>
    <p>Redirect: <code>{redirect}</code></p><p>Request ID: <code>{id}</code></p>
    <p>Only proceed if you started this connection and trust the exact redirect. Check <code>lmcp oauth list</code> locally and match this ID. Names are unverified.</p>
    <p>Run <code>lmcp oauth approve {id}</code> or <code>lmcp oauth reject {id}</code>, then continue here within ten minutes.</p>
    <form method="post" action="/continue"><input type="hidden" name="ticket" value="{ticket}"><button>Continue</button></form></main></html>"#)).into_response()
}

#[derive(Deserialize)]
pub(super) struct Continuation {
    ticket: String,
}

pub(super) async fn resume(
    State(s): State<Server>,
    body: Result<Form<Continuation>, FormRejection>,
) -> Response {
    let Ok(Form(Continuation { ticket })) = body else {
        return invalid("invalid_request");
    };
    exchange(s,move |tx| {
        let row=tx.query_row("SELECT id,redirect,status FROM grants WHERE ticket=? AND expires>unixepoch()",[digest(&ticket)],
            |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
        let Some((id,redirect,status))=row else {return Ok(invalid("invalid_request"))};
        let mut url=Url::parse(&redirect)?;
        match status.as_str() {
            "pending"=>return Ok(page(&id,&ticket,&redirect)),
            "approved"=>{
                let code=random();
                tx.execute("UPDATE grants SET status='code',ticket=NULL,code=?,expires=unixepoch()+120 WHERE id=?",params![digest(&code),id])?;
                url.query_pairs_mut().append_pair("code",&code);
            }
            "rejected"=>{
                tx.execute("DELETE FROM grants WHERE id=?",[id])?;
                url.query_pairs_mut().append_pair("error","access_denied");
            }
            _=>return Ok(invalid("invalid_request")),
        }
        let Some((_,encoded))=ticket.split_once('.') else {anyhow::bail!("invalid stored ticket")};
        if let Some(state)=serde_json::from_slice::<Option<String>>(&URL_SAFE_NO_PAD.decode(encoded)?)? {
            url.query_pairs_mut().append_pair("state",&state);
        }
        Ok(Redirect::to(url.as_str()).into_response())
    }).await
}

#[derive(Deserialize)]
pub(super) struct Token {
    grant_type: String,
    client_id: String,
    resource: String,
    scope: Option<String>,
    code: Option<String>,
    code_verifier: Option<String>,
    redirect_uri: Option<String>,
    refresh_token: Option<String>,
    client_secret: Option<String>,
}

pub(super) async fn token(
    State(s): State<Server>,
    headers: HeaderMap,
    body: Result<Form<Token>, FormRejection>,
) -> Response {
    let Ok(Form(t)) = body else {
        return invalid("invalid_request");
    };
    if headers.contains_key(header::AUTHORIZATION) || t.client_secret.is_some() {
        return invalid("invalid_client");
    }
    if t.resource != s.resource {
        return invalid("invalid_target");
    }
    if t.scope.as_deref().is_some_and(|scope| scope != SCOPE) {
        return invalid("invalid_scope");
    }
    exchange(s, move |tx| issue(tx, t)).await
}

fn issue(tx: &Transaction<'_>, t: Token) -> Result<Response> {
    let (id, refresh_allowed, remaining) = match t.grant_type.as_str() {
        "authorization_code" => {
            let (Some(code), Some(verifier), Some(redirect), None) =
                (t.code, t.code_verifier, t.redirect_uri, t.refresh_token)
            else {
                return Ok(invalid("invalid_request"));
            };
            if !(43..=128).contains(&verifier.len())
                || !verifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            {
                return Ok(invalid("invalid_grant"));
            }
            let row=tx.query_row("SELECT g.id,c.refresh_allowed FROM grants g JOIN clients c ON c.id=g.client
                WHERE g.client=? AND g.code=? AND g.challenge=? AND g.redirect=? AND g.expires>unixepoch()",
                params![t.client_id,digest(&code),digest(&verifier),redirect],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?))).optional()?;
            let Some((id, refresh)) = row else {
                return Ok(invalid("invalid_grant"));
            };
            (id, refresh, if refresh { 30 * 86400 } else { 3600 })
        }
        "refresh_token" => {
            let (Some(token), None, None, None) =
                (t.refresh_token, t.code, t.code_verifier, t.redirect_uri)
            else {
                return Ok(invalid("invalid_request"));
            };
            let hash = digest(&token);
            let row=tx.query_row("SELECT id,expires-unixepoch() FROM grants WHERE client=? AND refresh=? AND expires>unixepoch()",
                params![t.client_id,hash],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?))).optional()?;
            let Some((id, remaining)) = row else {
                // A replay is evidence that this family can no longer be trusted.
                tx.execute("DELETE FROM grants WHERE client=? AND id=(SELECT family FROM spent WHERE hash=?)",params![t.client_id,hash])?;
                return Ok(invalid("invalid_grant"));
            };
            // A fast refresh loop must not fill the private disk. This permits
            // over four rotations per hour for the entire 30-day family.
            if tx.execute("INSERT INTO spent SELECT ?1,?2 WHERE (SELECT count(*) FROM spent WHERE family=?2)<4096",params![hash,id])? == 0 {
                tx.execute("DELETE FROM grants WHERE id=?",[id])?;
                return Ok(invalid("invalid_grant"));
            }
            (id, true, remaining)
        }
        _ => return Ok(invalid("unsupported_grant_type")),
    };
    let access = random();
    let refresh = refresh_allowed.then(random);
    let ttl = remaining.min(3600);
    tx.execute(
        "UPDATE grants SET status='active',access=?,refresh=?,access_until=unixepoch()+?,
        expires=CASE WHEN code IS NULL THEN expires ELSE unixepoch()+? END,code=NULL WHERE id=?",
        params![
            digest(&access),
            refresh.as_deref().map(digest),
            ttl,
            remaining,
            id
        ],
    )?;
    let mut response =
        json!({"token_type":"Bearer","access_token":access,"expires_in":ttl,"scope":SCOPE});
    if let Some(token) = refresh {
        response["refresh_token"] = token.into();
    }
    Ok(Json(response).into_response())
}
