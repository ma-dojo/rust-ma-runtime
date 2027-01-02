//! Content backend facade.
//!
//! Every content operation in the runtime goes through this module. When an
//! embedded node has been installed at startup (`embedded` backend) the
//! operation runs in-process against [`EmbeddedNode`]; otherwise it is proxied
//! to the Kubo RPC API at `kubo_rpc_url` exactly as before.
//!
//! The function signatures keep the `kubo_url: &str` parameter so call sites
//! stay identical between backends; in embedded mode the URL is ignored.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use ma_core::config::Config;
use ma_core::{Did, DidDocumentResolver, Document, IpnsPathResolver};
use noyalib::compat::serde_yaml;
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::embedded::{EmbeddedNode, Limits};
use crate::startup::{get_bool_setting, get_u64_setting};

static EMBEDDED: OnceLock<Arc<EmbeddedNode>> = OnceLock::new();
/// Whether missing blocks and IPNS names may be read from a running Kubo
/// daemon (the migration read bridge; off when Kubo is not reachable).
static KUBO_BRIDGE: OnceLock<bool> = OnceLock::new();

fn kubo_bridge_enabled() -> bool {
    KUBO_BRIDGE.get().copied().unwrap_or(false)
}

/// The installed embedded node, if the runtime runs in embedded mode.
pub fn embedded() -> Option<&'static Arc<EmbeddedNode>> {
    EMBEDDED.get()
}

/// Whether the runtime runs against the embedded node rather than Kubo.
pub fn is_embedded() -> bool {
    EMBEDDED.get().is_some()
}

/// Short name of the active content backend for startup logs and status.
pub fn backend_name() -> &'static str {
    if is_embedded() {
        "embedded"
    } else {
        "kubo"
    }
}

/// Install the process-wide embedded node. Only callable once.
pub fn install_embedded(node: Arc<EmbeddedNode>) -> Result<()> {
    EMBEDDED
        .set(node)
        .map_err(|_| anyhow!("embedded content node already installed"))
}

/// Select and install the content backend from configuration.
///
/// `ipfs_backend` defaults to `embedded`; set it to `kubo` to keep proxying
/// every content operation to the Kubo RPC API at `kubo_rpc_url`.
pub fn install_backend_from_config(config: &Config) -> Result<()> {
    let backend = config
        .extra
        .get("ipfs_backend")
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("embedded");
    if backend.eq_ignore_ascii_case("kubo") {
        tracing::debug!("content backend: kubo ({})", config.kubo_rpc_url);
        return Ok(());
    }
    if !backend.eq_ignore_ascii_case("embedded") {
        bail!("unknown ipfs_backend {backend:?}: expected 'embedded' or 'kubo'");
    }
    let dir = embedded_data_dir(config)?;
    let limits = limits_from_config(config);
    let bridge = get_bool_setting(config, "embedded_kubo_bridge", true);
    let node = Arc::new(
        EmbeddedNode::open_with_limits(&dir, limits)
            .with_context(|| format!("opening embedded content node at {}", dir.display()))?,
    );
    tracing::debug!(
        dir = %node.root().display(),
        dht_server = node.limits().dht_server,
        max_store_bytes = node.limits().max_store_bytes,
        max_store_block_bytes = node.limits().max_store_block_bytes,
        kubo_read_bridge = bridge,
        "content backend: embedded"
    );
    let _ = KUBO_BRIDGE.set(bridge);
    install_embedded(node)
}

/// Build the [`Limits`] for the embedded node from config.yaml.
fn limits_from_config(config: &Config) -> Limits {
    let mut limits = Limits::default();
    limits.max_store_bytes =
        get_u64_setting(config, "embedded_max_store_bytes", limits.max_store_bytes);
    let mode = config
        .extra
        .get("embedded_dht_mode")
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("client");
    limits.dht_server = mode.eq_ignore_ascii_case("server");
    limits
}

/// Directory for the embedded node's blocks, pins and IPNS records.
///
/// Explicit `embedded_data_dir` wins; otherwise the node lives next to the log
/// file when its directory is known (so it follows ma-core's XDG resolution),
/// then `$XDG_DATA_HOME/ma/ipfs`, then `$HOME/.local/share/ma/ipfs`. All
/// runtimes on a machine share one content-addressed store, like a single Kubo
/// repo.
fn embedded_data_dir(config: &Config) -> Result<PathBuf> {
    if let Some(path) = config
        .extra
        .get("embedded_data_dir")
        .and_then(serde_yaml::Value::as_str)
    {
        return Ok(PathBuf::from(path));
    }
    if let Some(parent) = config.log_file.as_ref().and_then(|path| path.parent()) {
        return Ok(parent.join("ipfs"));
    }
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(data_home).join("ma").join("ipfs"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".local/share/ma/ipfs"));
    }
    bail!("cannot determine embedded data directory: set embedded_data_dir in config.yaml")
}

/// Shared HTTP client, re-exported for the Kubo-only call sites that remain.
pub use crate::kubo::client;

/// Waits for the content backend to become reachable.
pub async fn wait_until_ready(kubo_url: &str, attempts: u32) -> Result<()> {
    if is_embedded() {
        return Ok(());
    }
    let publisher = ma_core::ipfs::IpfsDidPublisher::new(kubo_url)
        .with_context(|| format!("invalid kubo_rpc_url: {kubo_url}"))?;
    publisher.wait_until_ready(attempts).await
}

fn cid_from_value(value: &str) -> String {
    let trimmed = value.trim();
    trimmed
        .strip_prefix("/ipfs/")
        .map_or_else(|| trimmed.to_string(), ToString::to_string)
}

/// Upper bounds for one Kubo read-bridge request. `block/get` is offline
/// (local blockstore only) and returns immediately; `name/resolve` may do a
/// DHT lookup inside Kubo, so it gets a longer budget and never runs
/// unboundedly.
const BRIDGE_BLOCK_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_IPNS_TIMEOUT: Duration = Duration::from_secs(10);

async fn bridge_block(kubo_url: &str, cid: &str) -> Result<Option<Vec<u8>>> {
    if !kubo_bridge_enabled() {
        return Ok(None);
    }
    let Ok(block) =
        tokio::time::timeout(BRIDGE_BLOCK_TIMEOUT, crate::kubo::block_get(kubo_url, cid)).await
    else {
        tracing::debug!(cid, "Kubo read bridge block/get timed out");
        return Ok(None);
    };
    let block = block?;
    if let Some(bytes) = &block {
        tracing::debug!(
            cid,
            bytes = bytes.len(),
            "fetched block through the Kubo read bridge"
        );
    }
    Ok(block)
}

async fn bridge_ipns(kubo_url: &str, ipns_path: &str) -> Result<Option<String>> {
    if !kubo_bridge_enabled() {
        return Ok(None);
    }
    let Ok(resolved) = tokio::time::timeout(
        BRIDGE_IPNS_TIMEOUT,
        crate::kubo::name_resolve(kubo_url, ipns_path),
    )
    .await
    else {
        tracing::debug!(ipns = ipns_path, "Kubo read bridge name/resolve timed out");
        return Ok(None);
    };
    let resolved = resolved?;
    if let Some(path) = &resolved {
        tracing::debug!(
            ipns = ipns_path,
            %path,
            "resolved IPNS through the Kubo read bridge"
        );
    }
    Ok(resolved)
}

/// Ensure `cid` and every block reachable from it are in the local embedded
/// store, lazily importing missing blocks from the Kubo read bridge.
async fn ensure_block(kubo_url: &str, node: &EmbeddedNode, cid: &str) -> Result<()> {
    let mut queue = vec![cid.to_string()];
    let mut seen = HashSet::new();
    while let Some(current) = queue.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        if let Some(children) = node.children(&current)? {
            queue.extend(children);
            continue;
        }
        let Some(bytes) = bridge_block(kubo_url, &current).await? else {
            if kubo_bridge_enabled() {
                bail!(
                    "block {current} is not in the local block store and the Kubo read bridge at {kubo_url} has no copy"
                );
            }
            bail!("block {current} is not in the local block store (Kubo read bridge disabled)");
        };
        node.put_verified_block(&current, &bytes)?;
        if let Some(children) = node.children(&current)? {
            queue.extend(children);
        }
    }
    Ok(())
}

async fn resolve_path_embedded(kubo_url: &str, node: &EmbeddedNode, path: &str) -> Result<String> {
    match node.resolve_path(path) {
        Ok(cid) => Ok(cid),
        Err(error) => {
            if path.starts_with("/ipns/") {
                if let Some(resolved) = bridge_ipns(kubo_url, path).await? {
                    return Ok(cid_from_value(&resolved));
                }
            }
            Err(error)
        }
    }
}

/// Resolve an IPNS name to its value path, locally or through the Kubo read
/// bridge. Used for the runtime's own IPNS root lookup.
pub async fn resolve_ipns_value(kubo_url: &str, name: &str) -> Result<Option<String>> {
    if let Some(node) = embedded() {
        return match node.resolve_ipns(name) {
            Ok(Some(value)) => Ok(Some(value)),
            Ok(None) => bridge_ipns(kubo_url, &format!("/ipns/{name}")).await,
            Err(error) => Err(error),
        };
    }
    crate::kubo::name_resolve(kubo_url, &format!("/ipns/{name}")).await
}

pub async fn dag_put<T: Serialize + Sync>(kubo_url: &str, value: &T) -> Result<String> {
    match embedded() {
        Some(node) => node.dag_put(value),
        None => crate::kubo::dag_put(kubo_url, value).await,
    }
}

pub async fn dag_get<T: DeserializeOwned>(kubo_url: &str, cid: &str) -> Result<T> {
    match embedded() {
        Some(node) => {
            ensure_block(kubo_url, node, cid).await?;
            node.dag_get(cid)
        }
        None => crate::kubo::dag_get(kubo_url, cid).await,
    }
}

pub async fn dag_resolve(kubo_url: &str, path: &str) -> Result<String> {
    match embedded() {
        Some(node) => resolve_path_embedded(kubo_url, node, path).await,
        None => crate::kubo::dag_resolve(kubo_url, path).await,
    }
}

pub async fn cat_bytes(kubo_url: &str, cid: &str) -> Result<Vec<u8>> {
    match embedded() {
        Some(node) => {
            ensure_block(kubo_url, node, cid).await?;
            node.cat_bytes(cid)
        }
        None => crate::kubo::cat_bytes(kubo_url, cid).await,
    }
}

pub async fn pin_add(kubo_url: &str, cid: &str) -> Result<()> {
    match embedded() {
        Some(node) => node.pin_add(cid),
        None => crate::kubo::pin_add(kubo_url, cid).await,
    }
}

pub async fn pin_update(kubo_url: &str, old_cid: &str, new_cid: &str) -> Result<()> {
    match embedded() {
        Some(node) => node.pin_update(old_cid, new_cid),
        None => crate::kubo::pin_update(kubo_url, old_cid, new_cid).await,
    }
}

pub async fn ipfs_add_bytes_unpinned(kubo_url: &str, data: Vec<u8>) -> Result<String> {
    match embedded() {
        Some(node) => node.add_bytes(&data, false),
        None => crate::kubo::ipfs_add_bytes_unpinned(kubo_url, data).await,
    }
}

/// Fetch `UnixFS`/raw content bytes for an `/ipfs/<cid>` or `/ipns/<name>`
/// path. Returns `Ok(None)` when the path cannot be resolved or holds no
/// readable content.
pub async fn cat_ipfs_path(kubo_url: &str, ipfs_path: &str) -> Result<Option<Vec<u8>>> {
    if let Some(node) = embedded() {
        let Ok(cid) = resolve_path_embedded(kubo_url, node, ipfs_path).await else {
            return Ok(None);
        };
        if ensure_block(kubo_url, node, &cid).await.is_err() {
            return Ok(None);
        }
        return Ok(node.cat_bytes(&cid).ok());
    }
    let base = kubo_url.trim_end_matches('/');
    let response = client()
        .post(format!("{base}/api/v0/cat"))
        .query(&[("arg", ipfs_path)])
        .send()
        .await?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let bytes = response.bytes().await?;
    Ok(Some(bytes.to_vec()))
}

/// Fetch the raw block bytes for an `/ipfs/<cid>` or `/ipns/<name>` path.
/// Returns `Ok(None)` when the path does not resolve or the block is missing.
pub async fn block_get_ipld_path(kubo_url: &str, ipfs_path: &str) -> Result<Option<Vec<u8>>> {
    let Ok(cid) = dag_resolve(kubo_url, ipfs_path).await else {
        return Ok(None);
    };
    if let Some(node) = embedded() {
        if ensure_block(kubo_url, node, &cid).await.is_err() {
            return Ok(None);
        }
        return node.block_bytes(&cid);
    }
    crate::kubo::block_get(kubo_url, &cid).await
}

/// Remote pinning services are a Kubo feature; the embedded node pins locally
/// and answers as if a running service already holds the CID.
pub async fn replace_named_remote_pin(
    kubo_url: &str,
    service: &str,
    name: &str,
    cid: &str,
    overwrite: bool,
) -> Result<usize> {
    match embedded() {
        Some(_) => {
            tracing::debug!(
                service,
                name,
                cid,
                overwrite,
                "remote pinning skipped: embedded content node pins locally"
            );
            Ok(0)
        }
        None => {
            crate::kubo::replace_named_remote_pin(kubo_url, service, name, cid, overwrite).await
        }
    }
}

/// DID document and IPNS path resolver for whichever content backend is active.
pub struct DidResolver {
    inner: ResolverInner,
}

enum ResolverInner {
    Embedded {
        node: Arc<EmbeddedNode>,
        kubo_url: String,
    },
    Kubo(ma_core::KuboDidResolver),
}

impl DidResolver {
    pub fn new(kubo_url: impl Into<String>, timeout: Duration) -> Self {
        let kubo_url = kubo_url.into();
        let kubo_url_for_kubo = kubo_url.clone();
        let inner = embedded().map_or_else(
            || {
                ResolverInner::Kubo(ma_core::KuboDidResolver::with_timeout(
                    kubo_url_for_kubo,
                    timeout,
                ))
            },
            |node| ResolverInner::Embedded {
                node: Arc::clone(node),
                kubo_url,
            },
        );
        Self { inner }
    }
}

fn embedded_resolve_error(did_key: String, error: &anyhow::Error) -> ma_core::Error {
    ma_core::Error::Resolution {
        did: did_key,
        detail: format!("{error:#}"),
    }
}

async fn resolve_did_embedded(
    node: &EmbeddedNode,
    kubo_url: &str,
    did: &str,
) -> ma_core::Result<Document> {
    let parsed = Did::try_from(did).map_err(ma_core::Error::Validation)?;
    let did_key = parsed.base_id();
    let ipns_path = format!("/ipns/{}", parsed.ipns);
    let value = match node.resolve_ipns(&parsed.ipns) {
        Ok(Some(value)) => Some(value),
        Ok(None) => bridge_ipns(kubo_url, &ipns_path)
            .await
            .map_err(|error| embedded_resolve_error(did_key.clone(), &error))?,
        Err(error) => return Err(embedded_resolve_error(did_key.clone(), &error)),
    };
    let Some(value) = value else {
        return Err(embedded_resolve_error(
            did_key,
            &anyhow!(
                "IPNS name {} has no local record and did not resolve via the Kubo read bridge",
                parsed.ipns
            ),
        ));
    };
    let cid = cid_from_value(&value);
    ensure_block(kubo_url, node, &cid)
        .await
        .map_err(|error| embedded_resolve_error(did_key.clone(), &error))?;
    let document: Document = node
        .dag_get_cbor(&cid)
        .map_err(|error| embedded_resolve_error(did_key.clone(), &error))?;
    document
        .validate()
        .map_err(|error| embedded_resolve_error(did_key.clone(), &anyhow!("{error}")))?;
    document
        .verify()
        .map_err(|error| embedded_resolve_error(did_key.clone(), &anyhow!("{error}")))?;
    let doc_did = Did::try_from(document.id.as_str())
        .map_err(|error| embedded_resolve_error(did_key.clone(), &anyhow!("{error}")))?;
    if doc_did.ipns != parsed.ipns {
        return Err(embedded_resolve_error(
            did_key,
            &anyhow!(
                "DID document IPNS mismatch: expected {} but document id is {}",
                parsed.base_id(),
                document.id
            ),
        ));
    }
    Ok(document)
}

#[async_trait]
impl DidDocumentResolver for DidResolver {
    async fn resolve(&self, did: &str) -> ma_core::Result<Document> {
        match &self.inner {
            ResolverInner::Embedded { node, kubo_url } => {
                resolve_did_embedded(node, kubo_url, did).await
            }
            ResolverInner::Kubo(kubo) => kubo.resolve(did).await,
        }
    }

    fn set_cache_ttls(&self, positive_ttl: Duration, negative_ttl: Duration) {
        if let ResolverInner::Kubo(kubo) = &self.inner {
            kubo.set_cache_ttls(positive_ttl, negative_ttl);
        }
    }

    fn cache_ttls(&self) -> Option<(Duration, Duration)> {
        match &self.inner {
            ResolverInner::Kubo(kubo) => kubo.cache_ttls(),
            ResolverInner::Embedded { .. } => None,
        }
    }
}

#[async_trait]
impl IpnsPathResolver for DidResolver {
    async fn resolve_ipns_path(&self, path: &str) -> ma_core::Result<String> {
        match &self.inner {
            ResolverInner::Embedded { node, kubo_url } => {
                if !path.starts_with("/ipns/") || path.len() <= "/ipns/".len() {
                    return Err(ma_core::Error::IpnsResolution {
                        path: path.to_string(),
                        detail: "expected a non-empty /ipns/<name> path".to_string(),
                    });
                }
                let cid = resolve_path_embedded(kubo_url, node, path)
                    .await
                    .map_err(|error| ma_core::Error::IpnsResolution {
                        path: path.to_string(),
                        detail: format!("{error:#}"),
                    })?;
                Ok(format!("/ipfs/{cid}"))
            }
            ResolverInner::Kubo(kubo) => kubo.resolve_ipns_path(path).await,
        }
    }
}
