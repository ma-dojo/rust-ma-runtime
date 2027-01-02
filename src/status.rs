use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{header, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use noyalib::compat::serde_yaml;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tower_http::cors::{Any, CorsLayer};
use tracing::{info, warn};

use crate::acl::SharedAcl;
use crate::crud::config::DEFAULT_OPERATOR_SOURCE;
use crate::embedded::PeerInfo;
use crate::entity::RuntimeManifest;

const OPERATOR_CONFIG_KEY: &str = "operator";

/// Corresponding Source for AGPL section 13. Taken from the `repository` field
/// in `Cargo.toml`, so a fork advertises its own source rather than upstream's.
const SOURCE_URL: &str = env!("CARGO_PKG_REPOSITORY");

fn source_url() -> Option<&'static str> {
    (!SOURCE_URL.is_empty()).then_some(SOURCE_URL)
}

#[derive(Default)]
pub struct Stats {
    pub our_did: String,
    pub endpoint_id: String,
    pub ipfs_requests: u64,
    pub started_at: u64,
    pub ipfs_publisher_enabled: bool,
    pub entity_names: Vec<String>,
    pub root_cid: Option<String>,
    pub kubo_rpc_url: String,
    /// DIDs that own this runtime; set via --owner / config or POST /claim.
    pub owners: Vec<String>,
    /// Path to config.yaml; used by /claim and shown on the status page.
    pub config_path: Option<PathBuf>,
}

pub type SharedStats = Arc<RwLock<Stats>>;

#[derive(Default)]
struct ProcessMetrics {
    pid: u32,
    vm_peak_kib: Option<u64>,
    vm_size_kib: Option<u64>,
    vm_rss_kib: Option<u64>,
    vm_data_kib: Option<u64>,
    threads: Option<u64>,
    open_fds: Option<u64>,
}

/// Last known copy of every Operator asset fetched from the configured source.
///
/// Assets are stored by content hash of `(source, path)` so a changed Operator
/// source never serves another source's files. A successful fetch replaces the
/// cached copy; a failed fetch falls back to it.
struct OperatorCache {
    dir: Option<PathBuf>,
    counter: AtomicU64,
}

impl OperatorCache {
    const fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            counter: AtomicU64::new(0),
        }
    }

    fn default_dir() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })?;
        Some(base.join("ma").join("operator-cache"))
    }

    fn file(&self, source: &str, path: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let mut hasher = Sha256::new();
        hasher.update(source.as_bytes());
        hasher.update([0u8]);
        hasher.update(path.as_bytes());
        Some(dir.join(hex::encode(hasher.finalize())))
    }

    fn get(&self, source: &str, path: &str) -> Option<Vec<u8>> {
        std::fs::read(self.file(source, path)?).ok()
    }

    fn put(&self, source: &str, path: &str, bytes: &[u8]) {
        let Some(file) = self.file(source, path) else {
            return;
        };
        let Some(dir) = file.parent() else {
            return;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let tmp = file.with_extension(format!(
            "tmp.{}.{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::write(&tmp, bytes).is_err() {
            return;
        }
        if std::fs::rename(&tmp, &file).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Combined axum router state for the status server.
#[derive(Clone)]
pub struct StatusState {
    pub stats: SharedStats,
    pub acl: SharedAcl,
    operator_cache: Arc<OperatorCache>,
}

pub fn spawn_status_server(stats: SharedStats, acl: SharedAcl, status_bind: SocketAddr) {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([header::CONTENT_TYPE]);

    let status_router = Router::new()
        .route("/", get(handle_index))
        .route("/status.json", get(handle_status_json))
        .route("/bootstrap.yaml", get(handle_bootstrap_yaml))
        .route("/ipfs/{*path}", get(handle_ipfs_path))
        .route("/ipns/{*path}", get(handle_ipns_path))
        .route("/ipld/{*path}", get(handle_ipld_path))
        .route("/operator", get(handle_operator_redirect))
        .route("/operator/", get(handle_operator_index))
        .route("/operator/{*path}", get(handle_operator_path))
        .route("/claim", post(handle_claim))
        .fallback(handle_operator_root_asset)
        .layer(cors)
        .with_state(StatusState {
            stats,
            acl,
            operator_cache: Arc::new(OperatorCache::new(OperatorCache::default_dir())),
        });

    tokio::spawn(async move {
        let listener = tokio::net::TcpListener::bind(status_bind)
            .await
            .expect("status server bind failed");
        info!(bind = %status_bind, "{}", crate::i18n::t("status-listening"));
        axum::serve(listener, status_router)
            .await
            .expect("status server failed");
    });
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

struct IndexView {
    our_did: String,
    endpoint_id: String,
    ipfs_requests: u64,
    uptime: u64,
    ipfs_enabled: bool,
    ipfs_peer: Option<PeerInfo>,
    entity_names: Vec<String>,
    root_cid: Option<String>,
    owners: Vec<String>,
    operator_path: Option<String>,
    config_path: Option<PathBuf>,
    process: ProcessMetrics,
}

impl IndexView {
    fn render(&self) -> String {
        let operator_trust_html = operator_source_trust_notice(self.operator_path.as_deref());
        let ipfs_status = if self.ipfs_enabled {
            "enabled"
        } else {
            "disabled"
        };
        let entities_html = if self.entity_names.is_empty() {
            "<em>none</em>".to_string()
        } else {
            self.entity_names
                .iter()
                .map(|n| format!("<code>#{n}</code>"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let ipns_html = did_to_ipns_path(&self.our_did).unwrap_or_else(|| "-".to_string());
        let config_path_html = self.config_path.as_ref().map_or_else(
            || "<em>unknown</em>".to_string(),
            |path| format!("<code>{}</code>", path.display()),
        );
        let root_cid_html = self.root_cid.as_deref().unwrap_or("-").to_string();
        let owner_html = if self.owners.is_empty() {
            "<em>unclaimed</em>".to_string()
        } else {
            self.owners.join("<br>")
        };
        let operator_html = self.operator_path.as_ref().map_or_else(
            || "<em>not configured</em>".to_string(),
            |path| format!(r#"<a href="/operator/">/operator/</a> <code>{path}</code>"#),
        );
        let source_html = source_url().map_or_else(
            || "<em>not configured</em>".to_string(),
            |url| format!(r#"<a href="{url}">{url}</a>"#),
        );
        let process = &self.process;
        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>Runtime status</title>
<style>body{{font-family:monospace;max-width:700px;margin:2em auto;background:#111;color:#eee}}
h1{{color:#7cf}}table{{border-collapse:collapse;width:100%}}
td,th{{padding:6px 12px;border:1px solid #333;text-align:left}}
th{{background:#222}}a{{color:#7cf}}.trust-warning{{border:1px solid #d99b32;padding:12px;color:#ffd27a}}</style></head>
<body>
<h1>間 Runtime</h1>
<table>
<tr><th>Field</th><th>Value</th></tr>
<tr><td>DID</td><td>{our_did}</td></tr>
<tr><td>IPNS</td><td>{ipns_html}</td></tr>
<tr><td>Config file</td><td>{config_path_html}</td></tr>
<tr><td>Endpoint ID (iroh)</td><td>{endpoint_id}</td></tr>
<tr><td>Uptime (seconds)</td><td>{uptime}</td></tr>
<tr><td>IPFS publisher</td><td>{ipfs_status}</td></tr>
<tr><td>IPFS publish requests</td><td>{ipfs_requests}</td></tr>
<tr><td>IPFS peer</td><td>{ipfs_peer_html}</td></tr>

<tr><td>Entities</td><td>{entities_html}</td></tr>
<tr><td>Runtime</td><td>{root_cid_html}</td></tr>
<tr><td>Operator</td><td>{operator_html}</td></tr>
<tr><td>Source</td><td>{source_html}</td></tr>
<tr><td>Owner</td><td>{owner_html}</td></tr>
<tr><td>Process PID</td><td>{pid}</td></tr>
<tr><td>Process threads</td><td>{threads}</td></tr>
<tr><td>Open file descriptors</td><td>{open_fds}</td></tr>
<tr><td>VmRSS</td><td>{vm_rss}</td></tr>
<tr><td>VmSize</td><td>{vm_size}</td></tr>
<tr><td>VmData</td><td>{vm_data}</td></tr>
<tr><td>VmPeak</td><td>{vm_peak}</td></tr>
</table>
{operator_trust_html}
<p><a href="/status.json">status.json</a> &bull; <a href="/bootstrap.yaml">bootstrap.yaml</a></p>
</body></html>"#,
            our_did = self.our_did,
            endpoint_id = self.endpoint_id,
            ipfs_requests = self.ipfs_requests,
            ipfs_peer_html = format_peer_info(self.ipfs_peer.as_ref()),
            uptime = self.uptime,
            pid = process.pid,
            threads = format_opt_count(process.threads),
            open_fds = format_opt_count(process.open_fds),
            vm_rss = format_opt_kib(process.vm_rss_kib),
            vm_size = format_opt_kib(process.vm_size_kib),
            vm_data = format_opt_kib(process.vm_data_kib),
            vm_peak = format_opt_kib(process.vm_peak_kib),
        )
    }
}

async fn handle_index(State(state): State<StatusState>) -> impl IntoResponse {
    let (
        our_did,
        endpoint_id,
        ipfs_requests,
        uptime,
        ipfs_enabled,
        entity_names,
        root_cid,
        owners,
        kubo_rpc_url,
        config_path,
    ) = {
        let s = state.stats.read().await;
        (
            s.our_did.clone(),
            s.endpoint_id.clone(),
            s.ipfs_requests,
            now_unix_secs().saturating_sub(s.started_at),
            s.ipfs_publisher_enabled,
            s.entity_names.clone(),
            s.root_cid.clone(),
            s.owners.clone(),
            s.kubo_rpc_url.clone(),
            s.config_path.clone(),
        )
    };
    let operator_path =
        manifest_config_string(&kubo_rpc_url, root_cid.as_deref(), OPERATOR_CONFIG_KEY).await;
    let view = IndexView {
        our_did,
        endpoint_id,
        ipfs_requests,
        uptime,
        ipfs_enabled,
        ipfs_peer: ipfs_peer(),
        entity_names,
        root_cid,
        owners,
        operator_path,
        config_path,
        process: process_metrics(),
    };
    Html(view.render())
}

async fn handle_status_json(State(state): State<StatusState>) -> impl IntoResponse {
    let shared_stats = &state.stats;
    let (
        our_did,
        endpoint_id,
        ipfs_requests,
        started_at,
        uptime,
        ipfs_enabled,
        entity_names,
        root_cid,
        kubo_rpc_url,
        config_path,
    ) = {
        let s = shared_stats.read().await;
        (
            s.our_did.clone(),
            s.endpoint_id.clone(),
            s.ipfs_requests,
            s.started_at,
            now_unix_secs().saturating_sub(s.started_at),
            s.ipfs_publisher_enabled,
            s.entity_names.clone(),
            s.root_cid.clone(),
            s.kubo_rpc_url.clone(),
            s.config_path.clone(),
        )
    };
    let operator_source =
        manifest_config_string(&kubo_rpc_url, root_cid.as_deref(), OPERATOR_CONFIG_KEY).await;
    let runtime: Value = root_cid.map_or(Value::Null, |cid| json!({ "/": cid }));
    let ipns = did_to_ipns_path(&our_did);
    let process = process_metrics();
    let ipfs_json = match ipfs_peer() {
        Some(info) => json!({
            "peer_id": info.peer_id,
            "listen_addrs": info.listen_addrs,
            "announce_addrs": info.announce_addrs,
            "dht_mode": info.dht_mode,
        }),
        None => Value::Null,
    };
    let body = json!({
        "did": our_did,
        "ipns": ipns,
        "endpoint_id": endpoint_id,
        "uptime_secs": uptime,
        "ipfs_publisher": ipfs_enabled,
        "ipfs_requests": ipfs_requests,
        "ipfs": ipfs_json,
        "started_at": started_at,
        "entity_names": entity_names,
        "config_path": config_path.map(|path| path.display().to_string()),
        "runtime": runtime,
        "source": source_url(),
        "operator": {
            "source": operator_source,
            "path": "/operator/",
        },
        "process": {
            "pid": process.pid,
            "threads": process.threads,
            "open_fds": process.open_fds,
            "memory": {
                "vm_peak_kib": process.vm_peak_kib,
                "vm_size_kib": process.vm_size_kib,
                "vm_rss_kib": process.vm_rss_kib,
                "vm_data_kib": process.vm_data_kib,
            }
        },
    });
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
}

fn did_to_ipns_path(did: &str) -> Option<String> {
    let identity = did.strip_prefix("did:ma:")?;
    Some(format!("/ipns/{identity}"))
}

/// The embedded IPFS peer's identity and addresses, or `None` when the runtime
/// is not running the embedded network layer (e.g. the Kubo backend).
fn ipfs_peer() -> Option<PeerInfo> {
    crate::content::embedded().and_then(|node| node.peer_info())
}

fn format_peer_info(peer: Option<&PeerInfo>) -> String {
    let Some(peer) = peer else {
        return "<em>not running</em>".to_string();
    };
    format!(
        "peer_id <code>{}</code><br>listen {}<br>announce {}<br>dht {}",
        peer.peer_id,
        format_addrs(&peer.listen_addrs),
        format_addrs(&peer.announce_addrs),
        peer.dht_mode,
    )
}

fn format_addrs(addrs: &[String]) -> String {
    if addrs.is_empty() {
        "<em>none</em>".to_string()
    } else {
        addrs
            .iter()
            .map(|address| format!("<code>{address}</code>"))
            .collect::<Vec<_>>()
            .join("<br>")
    }
}

async fn manifest_config_string(
    kubo_url: &str,
    root_cid: Option<&str>,
    key: &str,
) -> Option<String> {
    let Some(root_cid) = root_cid else {
        return default_config_string(key);
    };
    let Ok(manifest) = crate::content::dag_get::<RuntimeManifest>(kubo_url, root_cid).await else {
        return default_config_string(key);
    };
    let value = manifest
        .config
        .get(key)
        .and_then(serde_yaml::Value::as_str)
        .map(ToString::to_string)
        .or_else(|| default_config_string(key))?;
    normalize_operator_source(&value)
}

fn default_config_string(key: &str) -> Option<String> {
    (key == OPERATOR_CONFIG_KEY).then(|| DEFAULT_OPERATOR_SOURCE.to_string())
}

fn operator_source_trust_notice(source: Option<&str>) -> &'static str {
    if source == Some(DEFAULT_OPERATOR_SOURCE) {
        r#"<p class="trust-warning"><strong>Bootstrap trust:</strong> This default Operator copy is controlled by the ma maintainer's IPNS key. Do not treat that key as a trust root. Publish Operator under an IPNS key you control, then replace <code>/config/operator</code> with your own <code>/ipns/...</code> source.</p>"#
    } else {
        ""
    }
}

fn normalize_operator_source(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        return None;
    }
    if value.starts_with("/ipfs/") || value.starts_with("/ipns/") {
        Some(value.to_string())
    } else {
        Some(format!("/ipfs/{value}"))
    }
}

fn operator_asset_path(source: &str, path: &str) -> String {
    format!("{}/{path}", source.trim_end_matches('/'))
}

async fn handle_operator_redirect() -> impl IntoResponse {
    Redirect::permanent("/operator/")
}

async fn handle_operator_index(State(state): State<StatusState>) -> impl IntoResponse {
    serve_operator_path(state, "index.html").await
}

async fn handle_operator_path(
    State(state): State<StatusState>,
    Path(path): Path<String>,
) -> impl IntoResponse {
    let path = path.trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    serve_operator_path(state, path).await
}

async fn handle_operator_root_asset(
    State(state): State<StatusState>,
    uri: Uri,
) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');
    if path.is_empty() {
        return text_response(StatusCode::NOT_FOUND, "not found");
    }
    serve_operator_path(state, path).await
}

async fn handle_ipfs_path(
    State(state): State<StatusState>,
    Path(path): Path<String>,
) -> impl IntoResponse {
    handle_gateway_path(state, "ipfs", path).await
}

async fn handle_ipns_path(
    State(state): State<StatusState>,
    Path(path): Path<String>,
) -> impl IntoResponse {
    handle_gateway_path(state, "ipns", path).await
}

async fn handle_ipld_path(
    State(state): State<StatusState>,
    Path(path): Path<String>,
) -> impl IntoResponse {
    let path = path.trim_start_matches('/');
    if path.is_empty() || path.split('/').any(|part| part == "..") {
        return text_response(StatusCode::BAD_REQUEST, "invalid IPLD path");
    }

    let ipfs_path = if path.starts_with("ipfs/") || path.starts_with("ipns/") {
        format!("/{path}")
    } else {
        format!("/ipfs/{path}")
    };
    let kubo_rpc_url = state.stats.read().await.kubo_rpc_url.clone();
    match crate::content::block_get_ipld_path(&kubo_rpc_url, &ipfs_path).await {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => text_response(StatusCode::NOT_FOUND, "IPLD path not found"),
        Err(e) => {
            warn!(path = %ipfs_path, error = %format!("{e:#}"), "failed to relay IPLD block from the content backend");
            text_response(StatusCode::BAD_GATEWAY, "failed to fetch IPLD block")
        }
    }
}

async fn handle_gateway_path(
    state: StatusState,
    namespace: &'static str,
    path: String,
) -> axum::response::Response {
    let path = path.trim_start_matches('/');
    if path.is_empty() || path.split('/').any(|part| part == "..") {
        return text_response(StatusCode::BAD_REQUEST, "invalid gateway path");
    }

    let kubo_rpc_url = state.stats.read().await.kubo_rpc_url.clone();
    match gateway_bytes(&kubo_rpc_url, &format!("/{namespace}/{path}")).await {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type_for_path(path)),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => text_response(StatusCode::NOT_FOUND, "gateway path not found"),
        Err(e) => {
            warn!(namespace, path = %path, error = %format!("{e:#}"), "failed to relay gateway asset from the content backend");
            text_response(
                StatusCode::BAD_GATEWAY,
                "failed to fetch gateway asset from the content backend",
            )
        }
    }
}

async fn serve_operator_path(state: StatusState, path: &str) -> axum::response::Response {
    if path.split('/').any(|part| part == "..") {
        return text_response(StatusCode::BAD_REQUEST, "invalid operator path");
    }

    let (root_cid, kubo_rpc_url) = {
        let s = state.stats.read().await;
        (s.root_cid.clone(), s.kubo_rpc_url.clone())
    };
    let Some(operator_source) =
        manifest_config_string(&kubo_rpc_url, root_cid.as_deref(), OPERATOR_CONFIG_KEY).await
    else {
        return text_response(
            StatusCode::NOT_FOUND,
            "runtime /config/operator is not configured",
        );
    };

    let ipfs_path = operator_asset_path(&operator_source, path);
    match crate::content::cat_ipfs_path(&kubo_rpc_url, &ipfs_path).await {
        Ok(Some(bytes)) => {
            state.operator_cache.put(&operator_source, path, &bytes);
            operator_asset_response(path, bytes)
        }
        Ok(None) => state
            .operator_cache
            .get(&operator_source, path)
            .map_or_else(
                || text_response(StatusCode::NOT_FOUND, "operator asset not found"),
                |bytes| operator_asset_response(path, bytes),
            ),
        Err(e) => {
            warn!(path = %path, source = %operator_source, error = %format!("{e:#}"), "failed to proxy operator asset from IPFS");
            state
                .operator_cache
                .get(&operator_source, path)
                .map_or_else(
                    || {
                        text_response(
                            StatusCode::BAD_GATEWAY,
                            "failed to fetch operator asset from IPFS",
                        )
                    },
                    |bytes| operator_asset_response(path, bytes),
                )
        }
    }
}

fn operator_asset_response(path: &str, bytes: Vec<u8>) -> axum::response::Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type_for_path(path)),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}

/// Fetch bytes for an `/ipfs/…` or `/ipns/…` gateway path.
///
/// The Kubo backend's `cat` streams `UnixFS` file content but refuses
/// non-`UnixFS` nodes (DAG-CBOR manifests and DID documents fail with
/// `unknown node type`). When `cat` yields no content for a root path — no
/// subpath after the namespace — fall back to resolving the path to a CID and
/// reading its raw block, the same way `/ipld/{*path}` does.
async fn gateway_bytes(kubo_url: &str, ipfs_path: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let has_subpath = ipfs_path
        .strip_prefix("/ipfs/")
        .or_else(|| ipfs_path.strip_prefix("/ipns/"))
        .is_some_and(|rest| rest.contains('/'));
    let cat = crate::content::cat_ipfs_path(kubo_url, ipfs_path).await;
    if cat.as_ref().is_ok_and(Option::is_some) || has_subpath {
        return cat;
    }
    crate::content::block_get_ipld_path(kubo_url, ipfs_path).await
}

fn text_response(status: StatusCode, body: &str) -> axum::response::Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

fn content_type_for_path(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("css") => "text/css; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("ftl" | "txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn process_metrics() -> ProcessMetrics {
    let mut metrics = ProcessMetrics {
        pid: std::process::id(),
        ..Default::default()
    };
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(value) = line.strip_prefix("VmPeak:") {
                metrics.vm_peak_kib = parse_status_number(value);
            } else if let Some(value) = line.strip_prefix("VmSize:") {
                metrics.vm_size_kib = parse_status_number(value);
            } else if let Some(value) = line.strip_prefix("VmRSS:") {
                metrics.vm_rss_kib = parse_status_number(value);
            } else if let Some(value) = line.strip_prefix("VmData:") {
                metrics.vm_data_kib = parse_status_number(value);
            } else if let Some(value) = line.strip_prefix("Threads:") {
                metrics.threads = parse_status_number(value);
            }
        }
    }
    metrics.open_fds = std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|entries| entries.filter_map(Result::ok).count() as u64);
    metrics
}

fn parse_status_number(value: &str) -> Option<u64> {
    value.split_whitespace().next()?.parse().ok()
}

fn format_opt_count(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_string(), |n| n.to_string())
}

fn format_opt_kib(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_string(), |n| format!("{n} KiB"))
}

async fn handle_bootstrap_yaml(State(state): State<StatusState>) -> impl IntoResponse {
    let shared_stats = &state.stats;
    let (root_cid, kubo_rpc_url) = {
        let s = shared_stats.read().await;
        (s.root_cid.clone(), s.kubo_rpc_url.clone())
    };

    let Some(cid) = root_cid else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::CONTENT_TYPE, "text/plain")],
            "Runtime not yet initialised (no root CID)".to_string(),
        )
            .into_response();
    };

    match crate::bootstrap::export_bootstrap_yaml(&cid, &kubo_rpc_url).await {
        Ok(yaml) => (
            axum::http::StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/yaml; charset=utf-8")],
            yaml,
        )
            .into_response(),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "failed to export bootstrap.yaml");
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                format!("export failed: {e}"),
            )
                .into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct ClaimBody {
    owner: String,
}

async fn handle_claim(
    State(state): State<StatusState>,
    Json(body): Json<ClaimBody>,
) -> impl IntoResponse {
    let (owners, config_path) = {
        let s = state.stats.read().await;
        (s.owners.clone(), s.config_path.clone())
    };

    if owners.iter().any(|owner| owner == &body.owner) {
        return (
            axum::http::StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::json!({"owners": owners, "status": "already-claimed"}).to_string(),
        )
            .into_response();
    }

    if !owners.is_empty() {
        return (
            axum::http::StatusCode::CONFLICT,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::json!({"error": "already claimed", "owners": owners}).to_string(),
        )
            .into_response();
    }

    let new_owners = vec![body.owner.clone()];
    {
        let mut s = state.stats.write().await;
        s.owners.clone_from(&new_owners);
    }
    info!(owner = %body.owner, "{}", crate::i18n::t("runtime-claimed"));

    // Grant owner all capabilities in the live root ACL.
    grant_owners_in_acl(&state.acl, &new_owners).await;

    // Persist to config.yaml so the claim survives a restart.
    if let Some(ref path) = config_path {
        match persist_owners_to_config(path, &new_owners) {
            Ok(()) => info!("{}", crate::i18n::t("runtime-claim-persisted")),
            Err(e) => warn!(error = %format!("{e:#}"), "failed to persist owners to config.yaml"),
        }
    }

    (
        axum::http::StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        serde_json::json!({"owners": new_owners, "status": "claimed"}).to_string(),
    )
        .into_response()
}

/// Write the `owner` key as a YAML sequence into the config file at `path`.
///
/// The file is read as a raw YAML mapping, the key is inserted or updated,
/// and the result is written back with mode 0600.
pub fn persist_owners_to_config(path: &std::path::Path, owners: &[String]) -> anyhow::Result<()> {
    let yaml_text = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };

    let yaml_to_parse = if yaml_text.trim().is_empty() {
        "{}".to_string()
    } else {
        yaml_text
    };
    let mut config = ma_core::config::Config::from_yaml_str(&yaml_to_parse)?;

    config.config_path = Some(path.to_path_buf());

    let owners_val = serde_yaml::to_value(owners)?;
    config.extra.insert("owners", owners_val);

    crate::config_file::save_config(&config)?;
    Ok(())
}

/// Grant `owner` all capabilities (`"*"`) in the shared root ACL.
///
/// Called both at startup (when owner is already configured) and when
/// `POST /claim` fires, so the owner can immediately use RPC even before
/// any manifest ACL has been published.
/// Grant every DID in `owners` all capabilities (`["*"]`) in the shared root ACL.
///
/// Called at startup (from known owners list) and when `POST /claim` fires.
pub async fn grant_owners_in_acl(acl: &SharedAcl, owners: &[String]) {
    use ma_core::CapabilityEntry;
    let wildcard: std::collections::BTreeSet<String> = std::iter::once("*".to_string()).collect();
    let mut map = acl.write().await;
    for owner in owners {
        map.insert(owner.clone(), CapabilityEntry::Allow(wildcard.clone()));
    }
}

/// Publish a minimal `RuntimeManifest` to Kubo with an owner-only root ACL
/// and `/grp/owners` set. Returns the resulting root CID.
///
/// Called once during `POST /claim` when no manifest exists yet.
pub async fn bootstrap_minimal_manifest(
    kubo_rpc_url: &str,
    owners: &[String],
) -> anyhow::Result<String> {
    use crate::entity::{IpldLink, RuntimeManifest};
    use anyhow::Context as _;
    use ma_core::{AclMap, CapabilityEntry};

    // Unclaimed system (no owners): open ACL so DID publishing works out of the box.
    // Once an owner claims the runtime, the manifest is rebuilt with an owner-only ACL.
    let wildcard: std::collections::BTreeSet<String> = std::iter::once("*".to_string()).collect();
    let mut acl_map = AclMap::new();
    if owners.is_empty() {
        acl_map.insert("*".to_string(), CapabilityEntry::Allow(wildcard.clone()));
    } else {
        for owner in owners {
            acl_map.insert(owner.clone(), CapabilityEntry::Allow(wildcard.clone()));
        }
    }

    let acl_cid = crate::content::dag_put(kubo_rpc_url, &acl_map)
        .await
        .context("dag_put owner-only ACL")?;

    let owners_cid = crate::content::dag_put(kubo_rpc_url, &owners.to_vec())
        .await
        .context("dag_put owners group")?;

    let mut grp = std::collections::HashMap::new();
    grp.insert("owners".to_string(), IpldLink::new(&owners_cid));

    let mut config = std::collections::BTreeMap::new();
    config.insert(
        "name".to_string(),
        serde_yaml::Value::String(crate::crud::config::DEFAULT_RUNTIME_NAME.to_string()),
    );
    config.insert(
        "description".to_string(),
        serde_yaml::Value::String(crate::crud::config::DEFAULT_RUNTIME_DESCRIPTION.to_string()),
    );

    let manifest = RuntimeManifest {
        acl: Some(IpldLink::new(&acl_cid)),
        grp,
        config,
        ..Default::default()
    };

    let root_cid = crate::content::dag_put(kubo_rpc_url, &manifest)
        .await
        .context("dag_put minimal manifest")?;

    crate::content::pin_add(kubo_rpc_url, &root_cid)
        .await
        .context("pinning minimal manifest")?;

    Ok(root_cid)
}

#[cfg(test)]
mod tests {
    use super::{
        default_config_string, format_peer_info, gateway_bytes, normalize_operator_source,
        operator_asset_path, operator_source_trust_notice, OperatorCache, OPERATOR_CONFIG_KEY,
    };
    use crate::crud::config::DEFAULT_OPERATOR_SOURCE;
    use crate::embedded::PeerInfo;

    #[test]
    fn format_peer_info_reports_none_when_the_network_is_not_running() {
        assert_eq!(format_peer_info(None), "<em>not running</em>");
    }

    #[test]
    fn format_peer_info_lists_the_peer_id_and_addresses() {
        let peer = PeerInfo {
            peer_id: "12D3KooWExample".to_string(),
            listen_addrs: vec!["/ip4/203.0.113.7/tcp/4011".to_string()],
            announce_addrs: Vec::new(),
            dht_mode: "server",
        };
        let rendered = format_peer_info(Some(&peer));
        assert!(rendered.contains("12D3KooWExample"), "{rendered}");
        assert!(rendered.contains("/ip4/203.0.113.7/tcp/4011"), "{rendered}");
        assert!(rendered.contains("dht server"), "{rendered}");
        assert!(rendered.contains("announce <em>none</em>"), "{rendered}");
    }

    #[test]
    fn operator_default_source_is_hardcoded_ipns_path() {
        assert_eq!(
            default_config_string(OPERATOR_CONFIG_KEY).as_deref(),
            Some(DEFAULT_OPERATOR_SOURCE)
        );
        assert_eq!(
            normalize_operator_source(DEFAULT_OPERATOR_SOURCE).as_deref(),
            Some(DEFAULT_OPERATOR_SOURCE)
        );
        assert!(operator_source_trust_notice(Some(DEFAULT_OPERATOR_SOURCE)).contains("trust root"));
        assert_eq!(
            operator_source_trust_notice(Some("/ipns/user-controlled")),
            ""
        );
    }

    #[test]
    fn normalizes_operator_source_to_ipfs_or_ipns_path() {
        assert_eq!(
            normalize_operator_source("bafybeigdyrzt").as_deref(),
            Some("/ipfs/bafybeigdyrzt")
        );
        assert_eq!(
            normalize_operator_source("/ipfs/bafybeigdyrzt/").as_deref(),
            Some("/ipfs/bafybeigdyrzt")
        );
        assert_eq!(
            normalize_operator_source(
                "/ipns/k51qzi5uqu5dkw4n2093va9ydfnvex2rwfhy0jb0bb1p9giaoam465pdk1y726"
            )
            .as_deref(),
            Some("/ipns/k51qzi5uqu5dkw4n2093va9ydfnvex2rwfhy0jb0bb1p9giaoam465pdk1y726")
        );
        assert_eq!(normalize_operator_source("   "), None);
    }

    #[test]
    fn appends_operator_asset_path_to_source() {
        assert_eq!(
            operator_asset_path(
                "/ipns/k51qzi5uqu5dkw4n2093va9ydfnvex2rwfhy0jb0bb1p9giaoam465pdk1y726",
                "index.html"
            ),
            "/ipns/k51qzi5uqu5dkw4n2093va9ydfnvex2rwfhy0jb0bb1p9giaoam465pdk1y726/index.html"
        );
        assert_eq!(
            operator_asset_path("/ipfs/bafybeigdyrzt/", "style/operator.css"),
            "/ipfs/bafybeigdyrzt/style/operator.css"
        );
    }

    #[test]
    fn operator_cache_keeps_latest_copy_per_source_and_path() {
        let dir = crate::embedded::temp_root("operator-cache");
        let cache = OperatorCache::new(Some(dir.clone()));
        assert!(cache.get("/ipns/a", "index.html").is_none());

        cache.put("/ipns/a", "index.html", b"first");
        assert_eq!(
            cache.get("/ipns/a", "index.html").as_deref(),
            Some(&b"first"[..])
        );

        cache.put("/ipns/a", "index.html", b"second");
        assert_eq!(
            cache.get("/ipns/a", "index.html").as_deref(),
            Some(&b"second"[..])
        );
        assert!(cache.get("/ipns/b", "index.html").is_none());
        assert!(cache.get("/ipns/a", "app.js").is_none());
        assert!(OperatorCache::new(None)
            .get("/ipns/a", "index.html")
            .is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn block_get_fetches_ipfs_path_bytes() {
        let kubo = crate::testkubo::MockKubo::start().await;
        let bytes = vec![0xa1, 0x61, b'*', 0x81, 0x63, b'r', b'p', b'c'];
        let cid = kubo.add_bytes(bytes.clone()).await;
        let path = format!("/ipfs/{cid}");

        let fetched = crate::content::block_get_ipld_path(kubo.url(), &path)
            .await
            .expect("block get should succeed")
            .expect("block should exist");

        assert_eq!(fetched, bytes);
    }

    #[tokio::test]
    async fn gateway_falls_back_to_raw_block_for_non_unixfs_nodes() {
        let kubo = crate::testkubo::MockKubo::start().await;
        let bytes = vec![0xa1, 0x61, b'*', 0x81, 0x63, b'r', b'p', b'c'];
        let cid = kubo.add_bytes(bytes.clone()).await;
        kubo.reject_cat(&cid).await;
        let path = format!("/ipfs/{cid}");

        let fetched = gateway_bytes(kubo.url(), &path)
            .await
            .expect("gateway fetch should succeed")
            .expect("block should exist");

        assert_eq!(fetched, bytes);
    }
}
