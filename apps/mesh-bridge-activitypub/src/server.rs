//! The bridge's web side: profiles, posts it sent out, and its inbox. Plain
//! HTTP on a local address, meant to sit behind a web server that does TLS.

use crate::bridge::{Bridge, SELF};
use crate::sig;
use anyhow::Result;
use axum::body::{to_bytes, Body};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::Semaphore;

const MAX_BODY: usize = 1024 * 1024;
/// Messages being checked at once: each can cost a request to another server.
const MAX_CHECKING: usize = 32;

#[derive(Clone)]
struct App {
    bridge: Arc<Bridge>,
    checking: Arc<Semaphore>,
}

pub fn router(bridge: Arc<Bridge>) -> Router {
    let empty = |State(a): State<App>, uri: axum::http::Uri| async move { ap(Ok(Some(collection(&a.bridge.url(uri.path()))))) };
    Router::new()
        .route("/", get(about))
        .route("/robots.txt", get(|| async { "User-agent: *\nDisallow: /\n" }))
        .route("/.well-known/webfinger", get(webfinger))
        .route("/.well-known/nodeinfo", get(nodeinfo_link))
        .route("/nodeinfo/2.1", get(nodeinfo))
        .route("/bridge", get(|State(a): State<App>, h: HeaderMap| async move { profile(&a, SELF, &h) }))
        .route("/u/:name", get(|State(a): State<App>, Path(n): Path<String>, h: HeaderMap| async move { profile(&a, &n, &h) }))
        .route("/o/:id", get(object))
        .route("/inbox", post(inbox))
        .route("/bridge/inbox", post(inbox))
        .route("/u/:name/inbox", post(inbox))
        .route("/bridge/outbox", get(empty))
        .route("/bridge/followers", get(empty))
        .route("/u/:name/outbox", get(empty))
        .route("/u/:name/followers", get(empty))
        .with_state(App { bridge, checking: Arc::new(Semaphore::new(MAX_CHECKING)) })
}

/// We don't list what anyone posted, or count followers.
fn collection(id: &str) -> Value {
    json!({ "@context": "https://www.w3.org/ns/activitystreams", "id": id, "type": "OrderedCollection", "totalItems": 0, "orderedItems": [] })
}

fn reply(status: StatusCode, kind: &'static str, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, kind), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], Body::from(body)).into_response()
}

fn json_reply(kind: &'static str, r: Result<Option<Value>>) -> Response {
    match r {
        Ok(Some(v)) => reply(StatusCode::OK, kind, v.to_string()),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            eprintln!("error: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn ap(r: Result<Option<Value>>) -> Response {
    json_reply("application/activity+json", r)
}

fn html(body: String) -> Response {
    let csp = [(header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'")];
    (csp, reply(StatusCode::OK, "text/html; charset=utf-8", body)).into_response()
}

async fn about(State(a): State<App>, h: HeaderMap) -> Response {
    if h.get(header::ACCEPT).and_then(|a| a.to_str().ok()).is_some_and(|a| a.contains("json")) {
        return ap(a.bridge.instance_doc());
    }
    match a.bridge.about_page() {
        Ok(p) => html(p),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn wants_html(h: &HeaderMap) -> bool {
    let a = h.get(header::ACCEPT).and_then(|a| a.to_str().ok()).unwrap_or("");
    a.contains("text/html") && !a.contains("json")
}

fn page(title: &str, body: &str) -> Response {
    html(format!("<!doctype html><meta charset=\"utf-8\"><title>{}</title>{body}", crate::text::escape(title)))
}

fn profile(a: &App, name: &str, h: &HeaderMap) -> Response {
    match a.bridge.actor_doc(name) {
        Ok(Some(d)) if wants_html(h) => {
            let title = d["name"].as_str().unwrap_or("");
            page(title, &format!("<h1>{}</h1>{}", crate::text::escape(title), d["summary"].as_str().unwrap_or("")))
        }
        r => ap(r),
    }
}

async fn object(State(a): State<App>, Path(id): Path<String>, h: HeaderMap) -> Response {
    match a.bridge.sent_doc(&id) {
        Ok(Some(Ok(d))) if wants_html(&h) => page(d["name"].as_str().unwrap_or("Reply"), d["content"].as_str().unwrap_or("")),
        Ok(Some(Ok(d))) => ap(Ok(Some(d))),
        Ok(Some(Err(()))) => {
            let t = json!({ "@context": "https://www.w3.org/ns/activitystreams", "id": a.bridge.url(&format!("/o/{id}")), "type": "Tombstone" });
            reply(StatusCode::GONE, "application/activity+json", t.to_string())
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => ap(Err(e)),
    }
}

async fn webfinger(State(a): State<App>, Query(q): Query<HashMap<String, String>>) -> Response {
    match q.get("resource") {
        Some(r) => json_reply("application/jrd+json", a.bridge.webfinger_doc(r)),
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn nodeinfo_link(State(a): State<App>) -> Response {
    let l = json!({ "links": [{ "rel": "http://nodeinfo.diaspora.software/ns/schema/2.1", "href": a.bridge.url("/nodeinfo/2.1") }] });
    json_reply("application/json", Ok(Some(l)))
}

async fn nodeinfo() -> Response {
    let n = json!({
        "version": "2.1",
        "software": { "name": "socialmesh-bridge", "version": env!("CARGO_PKG_VERSION"), "repository": env!("CARGO_PKG_REPOSITORY") },
        "protocols": ["activitypub"], "services": { "inbound": [], "outbound": [] }, "openRegistrations": false,
        "usage": { "users": {} }, "metadata": {},
    });
    json_reply("application/json", Ok(Some(n)))
}

async fn inbox(State(a): State<App>, req: Request) -> Response {
    let Ok(_slot) = a.checking.try_acquire() else { return StatusCode::SERVICE_UNAVAILABLE.into_response() };
    let path = req.uri().path_and_query().map_or("/inbox".into(), |p| p.to_string());
    let mut headers: HashMap<String, String> = HashMap::new();
    for (k, v) in req.headers() {
        let Ok(v) = v.to_str() else { continue };
        headers.entry(k.as_str().to_string()).and_modify(|h| *h = format!("{h}, {v}")).or_insert_with(|| v.to_string());
    }
    let Ok(body) = to_bytes(req.into_body(), MAX_BODY).await else { return StatusCode::PAYLOAD_TOO_LARGE.into_response() };
    let signed = match sig::read(&headers, &a.bridge.domain, &path, &body, SystemTime::now()) {
        Ok(s) => s,
        Err(e) => return reply(StatusCode::UNAUTHORIZED, "text/plain", e.to_string()),
    };
    // The reason stays here: a stranger shouldn't learn what we can reach.
    let signer = match a.bridge.signer(&signed).await {
        Ok(s) => Some(s),
        Err(_) => a.bridge.farewell(&signed, &body).await.ok().flatten(),
    };
    let Some(signer) = signer else {
        return reply(StatusCode::UNAUTHORIZED, "text/plain", "couldn't check the signature".into());
    };
    match a.bridge.accept(&signer, &body) {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(e) => reply(StatusCode::BAD_REQUEST, "text/plain", e.to_string()),
    }
}
