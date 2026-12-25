use std::convert::Infallible;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::CorsLayer;

use crate::UiOptions;
use crate::deadbolt::{self, DeadboltState, json_response};
use crate::snapshot::{FleetPaths, PrCache, SnapshotStore};

const SSE_KEEPALIVE: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct AppState {
    store: Arc<SnapshotStore>,
    pr_cache: Arc<PrCache>,
    dist_dir: PathBuf,
}

pub fn build_router(
    paths: FleetPaths,
    store: Arc<SnapshotStore>,
    pr_cache: Arc<PrCache>,
    dist_dir: PathBuf,
) -> Router {
    let app_state = Arc::new(AppState {
        store,
        pr_cache,
        dist_dir,
    });
    let deadbolt_state = DeadboltState::new(paths);

    let api_router = Router::new()
        .route("/api/health", get(handle_health))
        .route("/api/snapshot", get(handle_snapshot))
        .route("/api/events", get(handle_events))
        .route("/api/project-prs", get(handle_project_prs))
        .with_state(Arc::clone(&app_state));

    Router::new()
        .merge(deadbolt::router(deadbolt_state))
        .merge(api_router)
        .fallback(get(handle_static).with_state(app_state))
        .layer(CorsLayer::permissive())
}

pub async fn run(paths: FleetPaths, opts: UiOptions) -> anyhow::Result<()> {
    let interval = if opts.interval < Duration::from_secs(5) {
        Duration::from_secs(crate::DEFAULT_POLL_INTERVAL_SECS)
    } else {
        opts.interval
    };
    let dist_dir = opts
        .dist_dir
        .unwrap_or_else(|| paths.agents_dir.join("ui").join("dist"));
    let dist_dir = std::fs::canonicalize(&dist_dir).unwrap_or(dist_dir);

    let store = SnapshotStore::new(paths.clone(), opts.as_host, interval)?;
    let poll_handle = store.start();
    let pr_cache = Arc::new(PrCache::new());

    let app = build_router(paths, store, pr_cache, dist_dir);
    let addr = format!("{}:{}", opts.bind, opts.port);
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind {addr}"))?;

    println!("Fleet Telemetry UI server listening on http://{addr}");
    tracing::info!(addr = %addr, "fleet-ui server listening");

    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    poll_handle.abort();
    result.context("http server error")
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn handle_health() -> Response {
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[derive(Deserialize)]
struct SnapshotQuery {
    #[serde(default)]
    refresh: Option<String>,
}

async fn handle_snapshot(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SnapshotQuery>,
) -> Response {
    let refresh = q.refresh.as_deref().unwrap_or("").to_lowercase();
    let (payload, stale) = state.store.get_snapshot().await;
    if matches!(refresh.as_str(), "1" | "true" | "yes") || stale {
        state.store.trigger_refresh();
    }
    let mut resp = (StatusCode::OK, payload).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn handle_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (rx, initial) = state.store.subscribe().await;
    let initial_stream = tokio_stream::iter(
        initial
            .into_iter()
            .map(|data| Ok::<Event, Infallible>(Event::default().event("snapshot").data(data))),
    );
    let updates_stream = BroadcastStream::new(rx).filter_map(|res| match res {
        Ok(data) => Some(Ok::<Event, Infallible>(
            Event::default().event("snapshot").data(data),
        )),
        Err(_) => None,
    });
    let stream = initial_stream.chain(updates_stream);

    Sse::new(stream).keep_alive(KeepAlive::new().interval(SSE_KEEPALIVE).text("keepalive"))
}

#[derive(Deserialize)]
struct PrQuery {
    #[serde(default)]
    repo: Option<String>,
}

async fn handle_project_prs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PrQuery>,
) -> Response {
    let repo = q.repo.as_deref().unwrap_or("").trim();
    if repo.is_empty()
        || !repo.contains('/')
        || repo.chars().any(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\\'))
    {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "invalid repo"}));
    }
    let (prs, err) = state.pr_cache.get(repo).await;
    match err {
        Some(e) => json_response(StatusCode::OK, json!({"repo": repo, "prs": [], "error": e})),
        None => json_response(StatusCode::OK, json!({"repo": repo, "prs": prs})),
    }
}

async fn handle_static(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let req_path = uri.path();
    if req_path.starts_with("/api/") {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({"error": "unknown api endpoint"}),
        );
    }

    if !state.dist_dir.is_dir() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "error": format!("frontend dist directory not found: {}", state.dist_dir.display())
            }),
        );
    }

    let clean = req_path.trim_start_matches('/');
    let target = if clean.is_empty() || clean == "." {
        state.dist_dir.join("index.html")
    } else {
        // Reject path traversal components.
        let rel_path = Path::new(clean);
        if rel_path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "forbidden"}));
        }
        let cand = state.dist_dir.join(rel_path);
        if cand.is_file() {
            cand
        } else {
            let has_ext = rel_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.contains('.'))
                .unwrap_or(false);
            if !has_ext {
                state.dist_dir.join("index.html")
            } else {
                return json_response(StatusCode::NOT_FOUND, json!({"error": "not found"}));
            }
        }
    };

    let data = match tokio::fs::read(&target).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({"error": "index.html not found"}),
            );
        }
    };

    let ctype = mime_for_path(&target);
    let cache_control = if target.file_name().and_then(|n| n.to_str()) == Some("index.html") {
        "no-cache"
    } else if req_path.starts_with("/assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };

    let mut resp = (StatusCode::OK, data).into_response();
    if let Ok(hv) = HeaderValue::from_str(ctype) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    resp
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
