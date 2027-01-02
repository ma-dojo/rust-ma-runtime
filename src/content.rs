//! Content backend facade.
//!
//! Every content operation in the runtime goes through this module. With the
//! `embedded` backend (the default) it runs in-process against
//! [`EmbeddedNode`]; with `kubo` it is proxied to the Kubo RPC API at
//! `kubo_rpc_url`. Function signatures keep the `kubo_url` parameter so call
//! sites are identical for both backends; embedded mode ignores it.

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

use crate::embedded::{value_to_cid, EmbeddedNode, Limits, NetworkConfig};
use crate::startup::get_u64_setting;

static EMBEDDED: OnceLock<Arc<EmbeddedNode>> = OnceLock::new();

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
fn install_embedded(node: Arc<EmbeddedNode>) -> Result<()> {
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
    let node = Arc::new(
        EmbeddedNode::open(&dir, limits)
            .with_context(|| format!("opening embedded content node at {}", dir.display()))?,
    );
    tracing::debug!(
        dir = %node.root().display(),
        dht_server = node.limits().dht_server,
        max_store_bytes = node.limits().max_store_bytes,
        max_store_block_bytes = node.limits().max_store_block_bytes,
        "content backend: embedded"
    );
    install_embedded(node)
}

/// Public IPFS bootstrap peers (`_dnsaddr.bootstrap.libp2p.io`), used when
/// `embedded_bootstrap_peers` is not set.
const DEFAULT_BOOTSTRAP_PEERS: &[&str] = &[
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmbLHAnMoJPWSCR5Zhtx6BHJX9KiKNN6tpvbUcqanj75Nb",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmcZf59bWwK5XFi76CZX8cbJ4BhTzzA3gU1ZjYZcYW3dwt",
];

/// Start the embedded node's libp2p network layer with the runtime's own IPNS
/// key, so its libp2p peer ID equals its `did:ma` name.
///
/// `embedded_bootstrap_peers` adds peers (e.g. a local Kubo or another runtime)
/// on top of the public bootstrap list; see [`NetworkConfig`] for the other
/// network keys.
pub fn start_embedded_network(config: &Config, secret: &[u8; 32]) -> Result<()> {
    let Some(node) = embedded() else {
        return Ok(());
    };
    let port = get_u64_setting(config, "embedded_swarm_port", 0);
    let listen_port =
        u16::try_from(port).context("embedded_swarm_port must be between 0 and 65535")?;
    node.enable_network(&NetworkConfig {
        secret: *secret,
        bootstrap: bootstrap_peers(config)?,
        listen_port,
        dht_server: node.limits().dht_server,
    })
}

/// The public bootstrap peers plus any `embedded_bootstrap_peers` from config.
fn bootstrap_peers(config: &Config) -> Result<Vec<String>> {
    let mut peers: Vec<String> = DEFAULT_BOOTSTRAP_PEERS
        .iter()
        .map(|address| (*address).to_string())
        .collect();
    let Some(extra) = config.extra.get("embedded_bootstrap_peers") else {
        return Ok(peers);
    };
    let Some(sequence) = extra.as_sequence() else {
        bail!("embedded_bootstrap_peers must be a YAML list of multiaddrs");
    };
    for entry in sequence {
        let address = entry
            .as_str()
            .ok_or_else(|| anyhow!("embedded_bootstrap_peers entries must be multiaddr strings"))?;
        if !peers.iter().any(|known| known == address) {
            peers.push(address.to_string());
        }
    }
    Ok(peers)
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

/// Waits for the content backend to become reachable.
pub async fn wait_until_ready(kubo_url: &str, attempts: u32) -> Result<()> {
    if is_embedded() {
        return Ok(());
    }
    let publisher = ma_core::ipfs::IpfsDidPublisher::new(kubo_url)
        .with_context(|| format!("invalid kubo_rpc_url: {kubo_url}"))?;
    publisher.wait_until_ready(attempts).await
}

/// Resolve an IPNS name to the CID it points at, using the embedded node's
/// local records. Returns `None` when no local record exists.
pub fn resolve_ipns_cid(name: &str) -> Result<Option<String>> {
    let node = embedded().ok_or_else(|| anyhow!("embedded content node is not installed"))?;
    Ok(node.resolve_ipns(name)?.map(|value| value_to_cid(&value)))
}

/// Store a serialisable value as a canonical `dag-cbor` block.
pub async fn dag_put<T: Serialize + Sync>(kubo_url: &str, value: &T) -> Result<String> {
    match embedded() {
        Some(node) => node.dag_put(value),
        None => crate::kubo::dag_put(kubo_url, value).await,
    }
}

/// Fetch a `dag-cbor` block and deserialise it from its `dag-json` shape.
pub async fn dag_get<T: DeserializeOwned>(kubo_url: &str, cid: &str) -> Result<T> {
    match embedded() {
        Some(node) => node.dag_get(cid),
        None => crate::kubo::dag_get(kubo_url, cid).await,
    }
}

/// Resolve an `/ipfs/<cid>`, `/ipns/<name>` or bare-CID path to a CID.
pub async fn dag_resolve(kubo_url: &str, path: &str) -> Result<String> {
    match embedded() {
        Some(node) => node.resolve_path(path),
        None => crate::kubo::dag_resolve(kubo_url, path).await,
    }
}

/// Fetch content bytes (`cat`), resolving `UnixFS` files.
pub async fn cat_bytes(kubo_url: &str, cid: &str) -> Result<Vec<u8>> {
    match embedded() {
        Some(node) => node.cat_bytes(cid),
        None => crate::kubo::cat_bytes(kubo_url, cid).await,
    }
}

/// Pin `cid` as a recursive root.
pub async fn pin_add(kubo_url: &str, cid: &str) -> Result<()> {
    match embedded() {
        Some(node) => node.pin_add(cid),
        None => crate::kubo::pin_add(kubo_url, cid).await,
    }
}

/// Move a recursive pin from `old_cid` to `new_cid`, adding `new_cid` when
/// `old_cid` was not pinned.
pub async fn pin_update(kubo_url: &str, old_cid: &str, new_cid: &str) -> Result<()> {
    match embedded() {
        Some(node) => node.pin_update(old_cid, new_cid),
        None => crate::kubo::pin_update(kubo_url, old_cid, new_cid).await,
    }
}

/// Add raw bytes as a `UnixFS` file without creating a pin.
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
        let Ok(cid) = node.resolve_path(ipfs_path) else {
            return Ok(None);
        };
        return Ok(node.cat_bytes(&cid).ok());
    }
    let base = kubo_url.trim_end_matches('/');
    let response = crate::kubo::client()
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
    Embedded(Arc<EmbeddedNode>),
    Kubo(ma_core::KuboDidResolver),
}

impl DidResolver {
    pub fn new(kubo_url: impl Into<String>, timeout: Duration) -> Self {
        let inner = embedded().map_or_else(
            || ResolverInner::Kubo(ma_core::KuboDidResolver::with_timeout(kubo_url, timeout)),
            |node| ResolverInner::Embedded(Arc::clone(node)),
        );
        Self { inner }
    }
}

fn resolve_did_embedded(node: &EmbeddedNode, did: &str) -> ma_core::Result<Document> {
    let parsed = Did::try_from(did).map_err(ma_core::Error::Validation)?;
    let did_key = parsed.base_id();
    let resolution_error = |error: anyhow::Error| ma_core::Error::Resolution {
        did: did_key.clone(),
        detail: format!("{error:#}"),
    };
    let value = node
        .resolve_ipns(&parsed.ipns)
        .map_err(resolution_error)?
        .ok_or_else(|| {
            resolution_error(anyhow!(
                "IPNS name {} has no record locally or on IPFS",
                parsed.ipns
            ))
        })?;
    let cid = value_to_cid(&value);
    let document: Document = node.dag_get_cbor(&cid).map_err(resolution_error)?;
    document
        .validate()
        .map_err(|error| resolution_error(anyhow!("{error}")))?;
    document
        .verify()
        .map_err(|error| resolution_error(anyhow!("{error}")))?;
    let doc_did = Did::try_from(document.id.as_str())
        .map_err(|error| resolution_error(anyhow!("{error}")))?;
    if doc_did.ipns != parsed.ipns {
        return Err(resolution_error(anyhow!(
            "DID document IPNS mismatch: expected {} but document id is {}",
            parsed.base_id(),
            document.id
        )));
    }
    Ok(document)
}

#[async_trait]
impl DidDocumentResolver for DidResolver {
    async fn resolve(&self, did: &str) -> ma_core::Result<Document> {
        match &self.inner {
            ResolverInner::Embedded(node) => resolve_did_embedded(node, did),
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
            ResolverInner::Embedded(_) => None,
        }
    }
}

#[async_trait]
impl IpnsPathResolver for DidResolver {
    async fn resolve_ipns_path(&self, path: &str) -> ma_core::Result<String> {
        match &self.inner {
            ResolverInner::Embedded(node) => {
                if !path.starts_with("/ipns/") || path.len() <= "/ipns/".len() {
                    return Err(ma_core::Error::IpnsResolution {
                        path: path.to_string(),
                        detail: "expected a non-empty /ipns/<name> path".to_string(),
                    });
                }
                let cid =
                    node.resolve_path(path)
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
