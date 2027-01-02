//! Embedded content layer: a local IPFS/IPLD store plus IPNS records.
//!
//! The node owns nothing but its own directories: a multihash block store,
//! recursive pins and locally published IPNS records. It implements the same
//! operations the runtime previously proxied to a Kubo daemon (`dag_put`,
//! `dag_get`, `add`, `cat`, `pin_add`, `pin_update`, `dag_resolve`,
//! `name_publish`, `name_resolve`)
//! without an external process.

pub mod ipld;
pub mod ipns;
pub mod limits;
mod network;
mod store;
pub mod unixfs;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use cid::Cid;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tracing::debug;

use crate::i18n;

pub use limits::Limits;

/// How long an IPNS record lookup may take when resolving a name.
const IPNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long publishing waits for a prior sequence number on IPFS before giving
/// up and starting from zero.
const IPNS_SEQUENCE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
/// How long a gateway fallback fetch for one block may take.
const GATEWAY_TIMEOUT: Duration = Duration::from_secs(20);
use network::Network;
pub use network::{NetworkConfig, PeerInfo};
use store::{BlockStore, CODEC_DAG_CBOR};

/// The CID a value path such as `/ipfs/<cid>` points at.
pub fn value_to_cid(value: &str) -> String {
    let trimmed = value.trim();
    trimmed
        .strip_prefix("/ipfs/")
        .unwrap_or(trimmed)
        .to_string()
}

fn parse_cid(cid: &str) -> Result<Cid> {
    Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))
}

/// Run a future to completion from synchronous code without stalling the
/// runtime's worker threads (requires the multi-threaded scheduler).
pub fn block_on<F: std::future::Future>(future: F) -> Result<F::Output> {
    let current = tokio::runtime::Handle::try_current()
        .map_err(|_| anyhow!("embedded IPFS network operations require a Tokio runtime"))?;
    if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
        bail!("embedded IPFS network operations cannot block a current-thread Tokio runtime");
    }
    Ok(tokio::task::block_in_place(|| current.block_on(future)))
}

#[cfg(test)]
pub fn temp_root(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ma-embedded-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An embedded, in-process content node rooted at a directory.
pub struct EmbeddedNode {
    store: Arc<BlockStore>,
    network: OnceLock<Network>,
    gateway_url: OnceLock<String>,
}

impl EmbeddedNode {
    /// Open (or create) a node rooted at `root`. The node is local-only until
    /// [`EmbeddedNode::enable_network`] attaches the libp2p layer.
    pub fn open(root: impl Into<PathBuf>, limits: Limits) -> Result<Self> {
        Ok(Self {
            store: Arc::new(BlockStore::open(root, limits)?),
            network: OnceLock::new(),
            gateway_url: OnceLock::new(),
        })
    }

    /// Configure the HTTP gateway used for blocks no IPFS peer provides.
    ///
    /// The gateway is only consulted when both the local store and the libp2p
    /// network fail. Fetched bytes are verified against the CID before they are
    /// cached, so a gateway cannot inject content under another CID.
    pub fn set_gateway_url(&self, url: &str) {
        let url = url.trim().trim_end_matches('/');
        if url.is_empty() {
            return;
        }
        let _ = self.gateway_url.set(url.to_string());
    }

    /// Start the libp2p network layer: blocks and IPNS records missing from the
    /// local store are fetched from IPFS peers, and pinned content is served
    /// over Bitswap.
    pub fn enable_network(&self, config: &NetworkConfig) -> Result<()> {
        let network = Network::spawn(config, Arc::clone(&self.store))?;
        self.network
            .set(network)
            .map_err(|_| anyhow!("the embedded network layer is already running"))?;
        for cid in self.store.pinned_roots() {
            self.provide(&cid);
        }
        Ok(())
    }

    /// Announce this node as a provider of `cid` on IPFS, when the network
    /// layer is running. Best effort: failures are logged by the swarm task.
    fn provide(&self, cid: &str) {
        let Some(network) = self.network.get() else {
            return;
        };
        match parse_cid(cid) {
            Ok(parsed) => network.provide_blocking(&parsed),
            Err(error) => debug!(
                %cid,
                kind = "provider",
                error = %format!("{error:#}"),
                "{}",
                i18n::t("embedded-dht-publish-failed")
            ),
        }
    }

    /// Directory holding blocks, pins and IPNS records.
    pub fn root(&self) -> &Path {
        self.store.root()
    }

    /// The running IPFS peer's identity and dialable addresses, or `None` when
    /// the network layer is not enabled.
    pub fn peer_info(&self) -> Option<PeerInfo> {
        self.network.get().map(Network::peer_info)
    }

    /// The limits this node enforces.
    pub fn limits(&self) -> &Limits {
        self.store.limits()
    }

    /// Store a serialisable value as a canonical `dag-cbor` block.
    ///
    /// Mirrors Kubo's `dag/put` with `input-codec=dag-json`: the value is
    /// serialised through `serde_json` first, so `{"/": "<cid>"}` maps become
    /// IPLD links and the resulting CID matches what Kubo would produce.
    pub fn dag_put<T: Serialize + Sync>(&self, value: &T) -> Result<String> {
        let json = serde_json::to_value(value)?;
        let ipld = ipld::json_to_ipld(json)?;
        let bytes = serde_ipld_dagcbor::to_vec(&ipld)
            .map_err(|e| anyhow!("failed to encode DAG-CBOR: {e}"))?;
        self.store.put_block(&bytes, CODEC_DAG_CBOR)
    }

    /// Store already-encoded DAG-CBOR bytes as a block (Kubo's `dag/put` with
    /// `input-codec=dag-cbor`). Used for signed DID documents, whose bytes must
    /// stay untouched so their proof keeps verifying.
    pub fn dag_put_cbor(&self, bytes: &[u8]) -> Result<String> {
        self.store.put_block(bytes, CODEC_DAG_CBOR)
    }

    /// Read a block's bytes, fetching it from IPFS peers when it is not
    /// stored locally.
    fn read_block(&self, cid: &str) -> Result<Vec<u8>> {
        self.read_block_cid(&parse_cid(cid)?)
            .with_context(|| format!("fetching {cid}"))
    }

    fn read_block_cid(&self, cid: &Cid) -> Result<Vec<u8>> {
        match self.store.get_block(cid) {
            Ok(bytes) => Ok(bytes),
            Err(local_miss) => {
                let network_error = match self.network.get() {
                    Some(network) => match network.fetch_block_blocking(cid) {
                        Ok(bytes) => {
                            self.store.put_fetched_block(cid, &bytes)?;
                            debug!(
                                %cid,
                                bytes = bytes.len(),
                                "{}",
                                i18n::t("embedded-block-fetched")
                            );
                            return Ok(bytes);
                        }
                        Err(error) => error.context(format!("fetching {cid} over IPFS")),
                    },
                    None => local_miss,
                };
                let Some(gateway) = self.gateway_url.get() else {
                    return Err(network_error);
                };
                let bytes = self
                    .fetch_block_from_gateway(gateway, cid)
                    .with_context(|| format!("fetching {cid} from gateway {gateway}"))
                    .with_context(|| format!("{network_error:#}"))?;
                debug!(
                    %cid,
                    bytes = bytes.len(),
                    "{}",
                    i18n::t("embedded-block-fetched")
                );
                Ok(bytes)
            }
        }
    }

    /// Fetch one block from the configured HTTP gateway and cache it.
    ///
    /// Gateways serve raw blocks with `?format=raw`; the bytes are verified by
    /// [`BlockStore::put_fetched_block`] before being stored.
    fn fetch_block_from_gateway(&self, gateway: &str, cid: &Cid) -> Result<Vec<u8>> {
        let url = format!("{gateway}/ipfs/{cid}?format=raw");
        let bytes = block_on(async move {
            let client = reqwest::Client::builder()
                .timeout(GATEWAY_TIMEOUT)
                .build()
                .context("building the gateway HTTP client")?;
            let response = client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("requesting {url}"))?;
            let status = response.status();
            if !status.is_success() {
                bail!("gateway returned HTTP {status} for {cid}");
            }
            response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .context("reading the gateway response")
        })??;
        self.store.put_fetched_block(cid, &bytes)?;
        Ok(bytes)
    }

    /// Fetch a `dag-cbor` block and deserialise it directly from DAG-CBOR
    /// (Kubo's `dag/get` with `output-codec=dag-cbor`), preserving IPLD links.
    pub fn dag_get_cbor<T: DeserializeOwned>(&self, cid: &str) -> Result<T> {
        let bytes = self.read_block(cid)?;
        serde_ipld_dagcbor::from_slice::<T>(&bytes)
            .map_err(|e| anyhow!("failed to decode DAG-CBOR block {cid}: {e}"))
    }

    /// Fetch a `dag-cbor` block and deserialise it from its `dag-json` shape.
    pub fn dag_get<T: DeserializeOwned>(&self, cid: &str) -> Result<T> {
        let bytes = self.read_block(cid)?;
        let ipld = serde_ipld_dagcbor::from_slice::<ipld_core::ipld::Ipld>(&bytes)
            .map_err(|e| anyhow!("failed to decode DAG-CBOR for {cid}: {e}"))?;
        let json = ipld::ipld_to_json(&ipld);
        serde_json::from_value(json)
            .map_err(|e| anyhow!("failed to deserialise block {cid} from `dag-json`: {e}"))
    }

    /// Add raw bytes as a `UnixFS` file (Kubo's default `add` profile).
    pub fn add_bytes(&self, data: &[u8], pin: bool) -> Result<String> {
        let cid = self.store.put_unixfs_file(data)?;
        if pin {
            self.store.pin_add(&cid)?;
            self.provide(&cid);
        }
        Ok(cid)
    }

    /// Fetch content bytes (`cat`), resolving `UnixFS` files.
    pub fn cat_bytes(&self, cid: &str) -> Result<Vec<u8>> {
        self.cat_cid(&parse_cid(cid)?)
    }

    fn cat_cid(&self, cid: &Cid) -> Result<Vec<u8>> {
        let bytes = self.read_block_cid(cid)?;
        match cid.codec() {
            unixfs::CODEC_DAG_PB => unixfs::read_file(&bytes, &mut |hash| {
                let child = Cid::try_from(hash)
                    .map_err(|e| anyhow!("invalid link CID in dag-pb node: {e}"))?;
                self.cat_cid(&child)
            }),
            unixfs::CODEC_RAW | CODEC_DAG_CBOR => Ok(bytes),
            other => bail!("unsupported codec {other:#x} for cat"),
        }
    }

    /// Raw block bytes for `cid` regardless of codec (Kubo's `block/get`).
    /// Returns `Ok(None)` when the block is neither local nor reachable over
    /// IPFS.
    pub fn block_bytes(&self, cid: &str) -> Result<Option<Vec<u8>>> {
        let parsed = parse_cid(cid)?;
        if self.store.has_block(&parsed) {
            return Ok(Some(self.store.get_block(&parsed)?));
        }
        if self.network.get().is_none() {
            return Ok(None);
        }
        Ok(Some(self.read_block_cid(&parsed)?))
    }

    pub fn pin_add(&self, cid: &str) -> Result<()> {
        self.store.pin_add(cid)?;
        self.provide(cid);
        Ok(())
    }

    pub fn pin_update(&self, old: &str, new: &str) -> Result<()> {
        self.store.pin_update(old, new)?;
        self.provide(new);
        Ok(())
    }

    /// Pin `cid` under `name`, replacing the previous CID pinned under that
    /// name (used for mutable documents like DID documents).
    pub fn pin_named(&self, name: &str, cid: &str) -> Result<()> {
        self.store.pin_named(name, cid)?;
        self.provide(cid);
        Ok(())
    }

    /// Resolve an `/ipfs/<cid>`, `/ipns/<name>` or bare-CID path to a CID.
    ///
    /// Subpaths under `/ipfs/<cid>/…` or `/ipns/<name>/…` are resolved by
    /// following `UnixFS` directory links.
    pub fn resolve_path(&self, path: &str) -> Result<String> {
        if !path.starts_with('/') {
            return Ok(path.to_string());
        }
        if let Some(rest) = path.strip_prefix("/ipfs/") {
            let mut parts = rest.split('/').filter(|part| !part.is_empty());
            let Some(root) = parts.next() else {
                bail!("unsupported content path {path:?}: expected /ipfs/<cid>");
            };
            let mut cid = parse_cid(root)?;
            let mut descended = false;
            for segment in parts {
                cid = self.directory_entry(&cid, segment)?;
                descended = true;
            }
            return Ok(if descended {
                cid.to_string()
            } else {
                root.to_string()
            });
        }
        if let Some(rest) = path.strip_prefix("/ipns/") {
            let mut parts = rest.split('/').filter(|part| !part.is_empty());
            let Some(name) = parts.next() else {
                bail!("unsupported content path {path:?}: expected /ipns/<name>");
            };
            let value = self
                .resolve_ipns(name)
                .with_context(|| format!("resolving {path}"))?;
            let Some(value) = value else {
                bail!("IPNS name {name} has no record locally or on IPFS");
            };
            let root = value_to_cid(&value);
            let mut cid = parse_cid(&root)?;
            let mut descended = false;
            for segment in parts {
                cid = self.directory_entry(&cid, segment)?;
                descended = true;
            }
            return Ok(if descended { cid.to_string() } else { root });
        }
        bail!(
            "unsupported content path {path:?}: expected a bare CID, /ipfs/<cid> or /ipns/<name>"
        );
    }

    /// Resolve one named entry in a `UnixFS` directory block.
    fn directory_entry(&self, directory: &Cid, name: &str) -> Result<Cid> {
        let block = self.read_block_cid(directory)?;
        let hash = unixfs::directory_entry(&block, name)?
            .ok_or_else(|| anyhow!("{directory} has no entry named {name:?}"))?;
        Cid::try_from(hash.as_slice())
            .with_context(|| format!("invalid link CID for {name:?} in {directory}"))
    }

    /// Publish a new IPNS record for `secret`, pointing at `value_cid`.
    ///
    /// `network_sequence` carries the highest sequence number known from the
    /// network for this name. It is used to continue the sequence when a
    /// previous publisher (for example Kubo) has already published records but
    /// no local record exists yet. Returns the published value path,
    /// `/ipfs/<cid>`.
    pub fn ipns_publish(
        &self,
        secret: &[u8; 32],
        value_cid: &str,
        lifetime_hours: u64,
        network_sequence: Option<u64>,
    ) -> Result<String> {
        let name_bytes = ipns::ipns_name_bytes_from_secret(secret)?;
        let local_sequence = self.store.local_ipns_sequence(&name_bytes)?;
        let network_sequence = match network_sequence {
            Some(sequence) => Some(sequence),
            None if local_sequence.is_none() => self.remote_ipns_sequence(&name_bytes),
            None => None,
        };
        let local_next = local_sequence.map_or(0, |seq| seq.saturating_add(1));
        let network_next = network_sequence.map_or(0, |seq| seq.saturating_add(1));
        let sequence = local_next.max(network_next);

        let value = format!("/ipfs/{}", value_to_cid(value_cid));
        let validity = ipns::validity_after_now(lifetime_hours);
        let record = ipns::create_record(secret, &value, validity, sequence, ipns::DEFAULT_TTL_NS)?;
        // Self-check: never persist a record that would not verify.
        ipns::verify_record(&name_bytes, &record, time::OffsetDateTime::now_utc())
            .context("newly created IPNS record failed verification")?;
        self.store.save_local_ipns(&name_bytes, &record)?;
        if let Some(network) = self.network.get() {
            network.publish_ipns_blocking(&name_bytes, &record);
        }
        self.provide(&value_to_cid(&value));
        let name = ma_core::ipns_from_secret(*secret)
            .context("failed to derive the IPNS name from the secret")?;
        debug!(
            %name,
            sequence,
            %value,
            "{}",
            i18n::t("embedded-ipns-published")
        );
        Ok(value)
    }

    /// The highest sequence number of a valid record for `name_bytes` known on
    /// IPFS, if any. Continues the sequence when a previous publisher (for
    /// example Kubo) already published records but there is no local record
    /// yet.
    fn remote_ipns_sequence(&self, name_bytes: &[u8]) -> Option<u64> {
        let network = self.network.get()?;
        let records = network
            .ipns_records_blocking(name_bytes, IPNS_SEQUENCE_LOOKUP_TIMEOUT)
            .ok()?;
        let now = time::OffsetDateTime::now_utc();
        records
            .iter()
            .filter_map(|bytes| ipns::verify_record(name_bytes, bytes, now).ok())
            .map(|record| record.sequence)
            .max()
    }

    /// Resolve an IPNS name from the local record store, falling back to the
    /// DHT when no usable local record exists.
    pub fn resolve_ipns(&self, name: &str) -> Result<Option<String>> {
        let name_bytes = ipns::ipns_name_bytes(name)?;
        let now = time::OffsetDateTime::now_utc();
        if let Some(bytes) = self.store.load_local_ipns(&name_bytes)? {
            match ipns::verify_record(&name_bytes, &bytes, now) {
                Ok(record) => return Ok(Some(record.value)),
                Err(error) => {
                    debug!(
                        name,
                        source = "local",
                        error = %format!("{error:#}"),
                        "{}",
                        i18n::t("embedded-ipns-record-rejected")
                    );
                }
            }
        }
        let Some(network) = self.network.get() else {
            return Ok(None);
        };
        let records = match network.ipns_records_blocking(&name_bytes, IPNS_LOOKUP_TIMEOUT) {
            Ok(records) => records,
            Err(error) => {
                debug!(
                    name,
                    error = %format!("{error:#}"),
                    "{}",
                    i18n::t("embedded-ipns-lookup-failed")
                );
                return Ok(None);
            }
        };
        let mut best: Option<(ipns::VerifiedIpnsRecord, Vec<u8>)> = None;
        for bytes in records {
            match ipns::verify_record(&name_bytes, &bytes, now) {
                Ok(record) => {
                    if best
                        .as_ref()
                        .is_none_or(|(current, _)| record.sequence > current.sequence)
                    {
                        best = Some((record, bytes));
                    }
                }
                Err(error) => {
                    debug!(
                        name,
                        source = "network",
                        error = %format!("{error:#}"),
                        "{}",
                        i18n::t("embedded-ipns-record-rejected")
                    );
                }
            }
        }
        let Some((record, bytes)) = best else {
            return Ok(None);
        };
        self.store.save_local_ipns(&name_bytes, &bytes)?;
        Ok(Some(record.value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::fs;
    use std::path::Path;

    fn open_node(root: &Path) -> EmbeddedNode {
        EmbeddedNode::open(root, Limits::default()).unwrap()
    }

    fn sequence(node: &EmbeddedNode, name: &str) -> Option<u64> {
        node.store
            .local_ipns_sequence(&ipns::ipns_name_bytes(name).unwrap())
            .unwrap()
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct TestLink {
        #[serde(rename = "/")]
        slash: String,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct TestNode {
        name: String,
        acl: TestLink,
        count: u64,
        tags: Vec<String>,
    }

    #[test]
    fn dag_put_get_round_trips_with_links() {
        let root = temp_root("dag");
        let node = open_node(&root);
        let value = TestNode {
            name: "room".into(),
            acl: TestLink {
                slash: "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku".into(),
            },
            count: 3,
            tags: vec!["a".into(), "b".into()],
        };
        let cid = node.dag_put(&value).unwrap();
        assert!(cid.starts_with("bafyrei"));
        let back: TestNode = node.dag_get(&cid).unwrap();
        assert_eq!(back, value);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn add_and_cat_round_trip() {
        let root = temp_root("cat");
        let node = open_node(&root);
        let cid = node.add_bytes(b"(define x 42)\n", false).unwrap();
        // UnixFS dag-pb files keep Kubo's CIDv0 form.
        assert!(cid.starts_with("Qm"));
        let out = node.cat_bytes(&cid).unwrap();
        assert_eq!(out, b"(define x 42)\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pin_add_and_update_track_roots() {
        let root = temp_root("pins");
        let node = open_node(&root);
        let old = node.dag_put(&serde_json::json!({"v": 1})).unwrap();
        let new = node.dag_put(&serde_json::json!({"v": 2})).unwrap();

        node.pin_add(&old).unwrap();
        assert_eq!(node.store.pins().len(), 1);
        assert_eq!(node.store.pins()[0], old);
        node.pin_update(&old, &new).unwrap();
        assert_eq!(node.store.pins().len(), 1);
        assert_eq!(node.store.pins()[0], new);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn gc_removes_unpinned_blocks() {
        let root = temp_root("gc");
        let node = open_node(&root);
        let kept = node.dag_put(&serde_json::json!({"v": "kept"})).unwrap();
        let dropped = node.dag_put(&serde_json::json!({"v": "dropped"})).unwrap();
        node.pin_add(&kept).unwrap();
        let removed = node.store.gc().unwrap();
        assert_eq!(removed, 1);
        assert!(node.dag_get::<serde_json::Value>(&kept).is_ok());
        assert!(node.dag_get::<serde_json::Value>(&dropped).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ipns_publish_and_resolve_round_trip() {
        let root = temp_root("ipns");
        let node = open_node(&root);
        let secret = [7u8; 32];
        let cid = node.dag_put(&serde_json::json!({"doc": 1})).unwrap();

        let value = node.ipns_publish(&secret, &cid, 24, None).unwrap();
        assert_eq!(value, format!("/ipfs/{cid}"));

        let name = ma_core::ipns_from_secret(secret).unwrap();
        let resolved = node.resolve_ipns(&name).unwrap().unwrap();
        assert_eq!(resolved, value);
        assert_eq!(sequence(&node, &name), Some(0));

        // Re-publishing bumps the sequence.
        let cid2 = node.dag_put(&serde_json::json!({"doc": 2})).unwrap();
        node.ipns_publish(&secret, &cid2, 24, None).unwrap();
        assert_eq!(sequence(&node, &name), Some(1));

        // An external hint above our local sequence also wins.
        let cid3 = node.dag_put(&serde_json::json!({"doc": 3})).unwrap();
        node.ipns_publish(&secret, &cid3, 24, Some(41)).unwrap();
        assert_eq!(sequence(&node, &name), Some(42));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolve_path_handles_ipfs_ipns_and_bare_cids() {
        let root = temp_root("resolve");
        let node = open_node(&root);
        let secret = [9u8; 32];
        let cid = node.dag_put(&serde_json::json!({"doc": 1})).unwrap();
        node.ipns_publish(&secret, &cid, 24, None).unwrap();
        let name = ma_core::ipns_from_secret(secret).unwrap();

        assert_eq!(node.resolve_path(&cid).unwrap(), cid);
        assert_eq!(node.resolve_path(&format!("/ipfs/{cid}")).unwrap(), cid);
        assert_eq!(node.resolve_path(&format!("/ipns/{name}")).unwrap(), cid);
    }

    #[test]
    fn resolve_path_walks_unixfs_directories() {
        use prost::Message;

        fn directory(entries: &[(&str, &Cid)]) -> Vec<u8> {
            let node = unixfs::PbNode {
                data: Some(
                    unixfs::UnixFsData {
                        r#type: Some(1),
                        ..Default::default()
                    }
                    .encode_to_vec(),
                ),
                links: entries
                    .iter()
                    .map(|(name, cid)| unixfs::PbLink {
                        hash: Some(cid.to_bytes()),
                        name: Some((*name).to_string()),
                        tsize: Some(0),
                    })
                    .collect(),
            };
            node.encode_to_vec()
        }

        let root = temp_root("dirpath");
        let node = open_node(&root);
        let file = node.add_bytes(b"hello", false).unwrap();
        let file_cid = parse_cid(&file).unwrap();

        let sub_block = directory(&[("app.js", &file_cid)]);
        let sub_cid = node
            .store
            .put_block(&sub_block, unixfs::CODEC_DAG_PB)
            .unwrap();
        let sub_parsed = parse_cid(&sub_cid).unwrap();
        let dir_block = directory(&[("index.html", &file_cid), ("i18n", &sub_parsed)]);
        let dir_cid = node
            .store
            .put_block(&dir_block, unixfs::CODEC_DAG_PB)
            .unwrap();

        assert_eq!(
            node.resolve_path(&format!("/ipfs/{dir_cid}/index.html"))
                .unwrap(),
            file
        );
        assert_eq!(
            node.resolve_path(&format!("/ipfs/{dir_cid}/i18n/app.js"))
                .unwrap(),
            file
        );
        assert!(node
            .resolve_path(&format!("/ipfs/{dir_cid}/missing.js"))
            .is_err());

        let secret = [11u8; 32];
        node.ipns_publish(&secret, &dir_cid, 24, None).unwrap();
        let name = ma_core::ipns_from_secret(secret).unwrap();
        assert_eq!(
            node.resolve_path(&format!("/ipns/{name}/index.html"))
                .unwrap(),
            file
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dht_server_is_opt_in() {
        assert!(!Limits::default().dht_server);
    }

    #[test]
    fn named_pin_replaces_previous_cid_and_survives_gc() {
        let root = temp_root("named-pin");
        let node = open_node(&root);
        let first = node.dag_put(&serde_json::json!({"doc": 1})).unwrap();
        node.pin_named("did:test", &first).unwrap();
        assert_eq!(node.store.gc().unwrap(), 0);
        let second = node.dag_put(&serde_json::json!({"doc": 2})).unwrap();
        node.pin_named("did:test", &second).unwrap();
        // The superseded revision is now unreferenced and gc evicts it.
        assert_eq!(node.store.gc().unwrap(), 1);
        assert!(node.dag_get::<serde_json::Value>(&second).is_ok());
        assert!(node.dag_get::<serde_json::Value>(&first).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn errors_say_what_went_wrong() {
        let root = temp_root("errors");
        let node = open_node(&root);

        let missing = "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";
        let err = node.cat_bytes(missing).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(missing), "{msg}");
        assert!(msg.contains("not in the local block store"), "{msg}");

        let err = node.dag_get::<serde_json::Value>("not-a-cid").unwrap_err();
        assert!(format!("{err:#}").contains("invalid CID"), "{err:#}");

        let name = ma_core::ipns_from_secret([3u8; 32]).unwrap();
        let err = node.resolve_path(&format!("/ipns/{name}")).unwrap_err();
        assert!(
            format!("{err:#}").contains("has no record locally or on IPFS"),
            "{err:#}"
        );

        let err = node.resolve_path("/something/else").unwrap_err();
        assert!(
            format!("{err:#}").contains("expected a bare CID"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn oversized_block_error_names_the_limit() {
        let root = temp_root("too-big");
        let limits = Limits {
            max_store_block_bytes: 16,
            ..Limits::default()
        };
        let node = EmbeddedNode::open(&root, limits).unwrap();
        let err = node
            .add_bytes(b"0123456789abcdef0123456789", false)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("exceeds the 16-byte store block limit"),
            "{msg}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn store_quota_reclaims_unpinned_blocks() {
        let root = temp_root("quota-reclaim");
        let limits = Limits {
            max_store_bytes: 60,
            ..Limits::default()
        };
        let node = EmbeddedNode::open(&root, limits).unwrap();
        let pinned = node.dag_put(&serde_json::json!({"v": 0})).unwrap();
        node.pin_add(&pinned).unwrap();

        let first = node
            .add_bytes(&[1u8; 32], false)
            .expect("first unpinned block fits");
        let second = node
            .add_bytes(&[2u8; 32], false)
            .expect("quota gc frees the first unpinned block");
        assert!(node.dag_get::<serde_json::Value>(&pinned).is_ok());
        assert!(node.cat_bytes(&first).is_err());
        assert_eq!(node.cat_bytes(&second).unwrap(), vec![2u8; 32]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn store_quota_refuses_when_a_single_block_exceeds_it() {
        let root = temp_root("quota-full");
        let limits = Limits {
            max_store_bytes: 20,
            ..Limits::default()
        };
        let node = EmbeddedNode::open(&root, limits).unwrap();
        let err = node.add_bytes(&[1u8; 32], false).unwrap_err();
        assert!(err.to_string().contains("cache quota"), "{err}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pinned_content_is_exempt_from_cache_quota() {
        let root = temp_root("pinned-exempt");
        let limits = Limits {
            max_store_bytes: 100,
            ..Limits::default()
        };
        let node = EmbeddedNode::open(&root, limits).unwrap();
        for byte in 0u8..3 {
            let data = vec![byte; 32];
            let cid = node
                .add_bytes(&data, false)
                .unwrap_or_else(|err| panic!("pinned content must fit: {err}"));
            node.pin_add(&cid).unwrap();
            assert_eq!(node.cat_bytes(&cid).unwrap(), data);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn large_content_is_chunked_into_small_blocks() {
        let root = temp_root("chunked");
        let node = open_node(&root);
        // A 14 MiB behaviour wasm, like the ones the python actor runtime uses.
        let size = 14 * 1024 * 1024;
        let data: Vec<u8> = (0..size).map(|i: u32| (i % 251) as u8).collect();
        let cid = node.add_bytes(&data, false).unwrap();
        assert_eq!(node.cat_bytes(&cid).unwrap(), data);

        // 14 MiB at 256 KiB chunks → 56 leaves + 1 root, every block small.
        let (blocks, largest) = block_stats(&root);
        assert_eq!(blocks, 57);
        assert!(largest < 300_000, "largest block was {largest} bytes");

        // Pinning the root keeps every leaf alive across GC.
        node.pin_add(&cid).unwrap();
        assert_eq!(node.store.gc().unwrap(), 0);
        assert_eq!(node.cat_bytes(&cid).unwrap(), data);
        let _ = fs::remove_dir_all(root);
    }

    /// A tiny HTTP gateway serving one raw block, enough to prove the fallback
    /// path fetches and verifies a block no IPFS peer provides.
    #[allow(clippy::literal_string_with_formatting_args)] // axum path syntax, not a format string
    async fn spawn_gateway(cid: &str, body: Vec<u8>) -> String {
        use axum::extract::Path as AxumPath;
        use axum::routing::get;

        let wanted = cid.to_string();
        let app = axum::Router::new().route(
            "/ipfs/{cid}",
            get(move |AxumPath(requested): AxumPath<String>| {
                let wanted = wanted.clone();
                let body = body.clone();
                async move {
                    if requested == wanted {
                        (axum::http::StatusCode::OK, body)
                    } else {
                        (axum::http::StatusCode::NOT_FOUND, Vec::new())
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn gateway_fetches_a_block_no_peer_provides() {
        let source = open_node(&temp_root("gateway-source"));
        let cid = source
            .dag_put(&serde_json::json!({"from": "gateway"}))
            .unwrap();
        let parsed = parse_cid(&cid).unwrap();
        let bytes = source.store.get_block(&parsed).unwrap();
        let gateway = spawn_gateway(&cid, bytes.clone()).await;

        let target = open_node(&temp_root("gateway-target"));
        target.set_gateway_url(&gateway);

        assert_eq!(target.read_block(&cid).unwrap(), bytes);
        // The fetched block is cached, so it is served locally from now on.
        assert!(target.store.has_block(&parsed));
        assert_eq!(target.read_block(&cid).unwrap(), bytes);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn gateway_bytes_that_do_not_match_the_cid_are_refused() {
        let source = open_node(&temp_root("gateway-bad-source"));
        let cid = source
            .dag_put(&serde_json::json!({"expected": true}))
            .unwrap();
        let gateway = spawn_gateway(&cid, b"not the block".to_vec()).await;

        let target = open_node(&temp_root("gateway-bad-target"));
        target.set_gateway_url(&gateway);

        let err = target.read_block(&cid).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("does not match the CID"), "{msg}");
        assert!(!target.store.has_block(&parse_cid(&cid).unwrap()));
    }

    fn block_stats(root: &Path) -> (usize, u64) {
        let mut count = 0usize;
        let mut largest = 0u64;
        for shard in fs::read_dir(root.join("blocks")).unwrap() {
            let shard = shard.unwrap();
            if !shard.path().is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path()).unwrap() {
                let entry = entry.unwrap();
                count += 1;
                largest = largest.max(entry.metadata().unwrap().len());
            }
        }
        (count, largest)
    }
}
