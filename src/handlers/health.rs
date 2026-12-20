//! Readiness probe. Unauthenticated, so it reveals nothing beyond ready / not ready:
//! no bucket names, paths, or error text.

use axum::{
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::future::join_all;
use std::{path::Path, sync::Arc, time::Duration};

use crate::state::AppState;

/// How long one bucket's storage may take to answer a `stat`. Short on purpose: a probe
/// that waits as long as a real request would make the orchestrator slow to notice a
/// hung mount.
const STORAGE_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// `GET /health/ready` — 200 when every bucket's storage directory answers a `stat`
/// within [`STORAGE_CHECK_TIMEOUT`], 503 otherwise. Buckets are checked concurrently,
/// so one hung mount bounds the probe at the timeout instead of the sum of them.
pub async fn ready(State(state): State<Arc<AppState>>) -> Response {
    let checks = state.storage_map.values().map(|path| storage_is_ready(path));
    let ready = join_all(checks).await.into_iter().all(|ok| ok);

    let (status, body) = if ready {
        (StatusCode::OK, r#"{"status":"ready"}"#)
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, r#"{"status":"not_ready"}"#)
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")],
        body,
    )
        .into_response()
}

async fn storage_is_ready(path: &Path) -> bool {
    // A stat stuck on a dead NFS mount is abandoned, not cancelled, same as in the
    // request timeout middleware. It keeps its blocking thread until the mount answers.
    matches!(
        tokio::time::timeout(STORAGE_CHECK_TIMEOUT, tokio::fs::metadata(path)).await,
        Ok(Ok(meta)) if meta.is_dir()
    )
}
