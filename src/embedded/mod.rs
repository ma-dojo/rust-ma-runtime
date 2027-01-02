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
mod store;
pub mod unixfs;

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use cid::Cid;
use serde::de::DeserializeOwned;
use serde::Serialize;

pub use limits::Limits;
use store::{BlockStore, CODEC_DAG_CBOR};

/// An embedded, in-process content node rooted at a directory.
pub struct EmbeddedNode {
    store: BlockStore,
}

// The public API is async to mirror the Kubo-backed content surface, so both
// backends can sit behind one trait without changing call sites.
#[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
impl EmbeddedNode {
    /// Open (or create) a node rooted at `root` with the default [`Limits`].
    #[allow(dead_code)] // used by tests and the embedded network layer
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_limits(root, Limits::default())
    }

    /// Open (or create) a node rooted at `root` with explicit [`Limits`].
    pub fn open_with_limits(root: impl Into<PathBuf>, limits: Limits) -> Result<Self> {
        Ok(Self {
            store: BlockStore::open_with_limits(root, limits)?,
        })
    }

    /// Directory holding blocks, pins and IPNS records.
    pub fn root(&self) -> &Path {
        self.store.root()
    }

    /// The limits this node enforces.
    pub const fn limits(&self) -> &Limits {
        self.store.limits()
    }

    /// Whether `cid` may be served to a remote peer.
    #[allow(dead_code)] // enforced by the embedded network layer
    pub fn is_servable(&self, cid: &str) -> bool {
        Cid::try_from(cid).is_ok_and(|cid| self.store.is_servable(&cid))
    }

    /// Store a serialisable value as a canonical `dag-cbor` block.
    ///
    /// Mirrors Kubo's `dag/put` with `input-codec=dag-json`: the value is
    /// serialised through `serde_json` first, so `{"/": "<cid>"}` maps become
    /// IPLD links and the resulting CID matches what Kubo would produce.
    pub async fn dag_put<T: Serialize + Sync>(&self, value: &T) -> Result<String> {
        let json = serde_json::to_value(value)?;
        let ipld = ipld::json_to_ipld(json)?;
        let bytes = serde_ipld_dagcbor::to_vec(&ipld)
            .map_err(|e| anyhow!("failed to encode DAG-CBOR: {e}"))?;
        self.store.put_block(&bytes, CODEC_DAG_CBOR)
    }

    /// Store already-encoded DAG-CBOR bytes as a block (Kubo's `dag/put` with
    /// `input-codec=dag-cbor`). Used for signed DID documents, whose bytes must
    /// stay untouched so their proof keeps verifying.
    pub async fn dag_put_cbor(&self, bytes: &[u8]) -> Result<String> {
        self.store.put_block(bytes, CODEC_DAG_CBOR)
    }

    /// Fetch a `dag-cbor` block and deserialise it directly from DAG-CBOR
    /// (Kubo's `dag/get` with `output-codec=dag-cbor`), preserving IPLD links.
    pub async fn dag_get_cbor<T: DeserializeOwned>(&self, cid: &str) -> Result<T> {
        let parsed = Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))?;
        let bytes = self
            .store
            .get_block(&parsed)
            .with_context(|| format!("fetching {cid}"))?;
        serde_ipld_dagcbor::from_slice::<T>(&bytes)
            .map_err(|e| anyhow!("failed to decode DAG-CBOR block {cid}: {e}"))
    }

    /// Fetch a `dag-cbor` block and deserialise it from its `dag-json` shape.
    pub async fn dag_get<T: DeserializeOwned>(&self, cid: &str) -> Result<T> {
        let parsed = Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))?;
        let bytes = self
            .store
            .get_block(&parsed)
            .with_context(|| format!("fetching {cid}"))?;
        let ipld = serde_ipld_dagcbor::from_slice::<ipld_core::ipld::Ipld>(&bytes)
            .map_err(|e| anyhow!("failed to decode DAG-CBOR for {cid}: {e}"))?;
        let json = ipld::ipld_to_json(&ipld);
        serde_json::from_value(json)
            .map_err(|e| anyhow!("failed to deserialise block {cid} from `dag-json`: {e}"))
    }

    /// Add raw bytes as a `UnixFS` file (Kubo's default `add` profile).
    pub async fn add_bytes(&self, data: Vec<u8>, pin: bool) -> Result<String> {
        let cid = self.store.put_unixfs_file(&data)?;
        if pin {
            self.store.pin_add(&cid)?;
        }
        Ok(cid)
    }

    /// Fetch content bytes (`cat`), resolving `UnixFS` files.
    pub async fn cat_bytes(&self, cid: &str) -> Result<Vec<u8>> {
        let parsed = Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))?;
        self.store.cat(&parsed)
    }

    pub async fn pin_add(&self, cid: &str) -> Result<()> {
        self.store.pin_add(cid)
    }

    pub async fn pin_update(&self, old: &str, new: &str) -> Result<()> {
        self.store.pin_update(old, new)
    }

    #[allow(dead_code)] // exposed for GC wiring and tests
    pub fn pins(&self) -> Vec<String> {
        self.store.pins()
    }

    /// Garbage-collect blocks not reachable from any pinned root.
    #[allow(dead_code)] // exposed for quota management and tests
    pub fn gc(&self) -> Result<usize> {
        self.store.gc()
    }

    /// Resolve an `/ipfs/<cid>`, `/ipns/<name>` or bare-CID path to a CID.
    pub async fn resolve_path(&self, path: &str) -> Result<String> {
        if !path.starts_with('/') {
            return Ok(path.to_string());
        }
        if let Some(cid) = path.strip_prefix("/ipfs/") {
            if !cid.is_empty() && !cid.contains('/') {
                return Ok(cid.to_string());
            }
        }
        if let Some(name) = path.strip_prefix("/ipns/") {
            let name = name.trim_end_matches('/');
            if name.is_empty() || name.contains('/') {
                bail!("unsupported IPNS path {path:?}");
            }
            if let Some(value) = self.resolve_ipns(name).await? {
                return Ok(value
                    .trim_start_matches('/')
                    .strip_prefix("ipfs/")
                    .map_or_else(|| value.trim().to_string(), ToString::to_string));
            }
            bail!("IPNS name {name} did not resolve locally");
        }
        bail!("unsupported content path {path:?}");
    }

    /// Publish a new IPNS record for `secret`, pointing at `value_cid`.
    ///
    /// `network_sequence` carries the highest sequence number known from the
    /// network for this name. It is used to continue the sequence when a
    /// previous publisher (for example Kubo) has already published records but
    /// no local record exists yet. Returns the published value path,
    /// `/ipfs/<cid>`.
    pub async fn ipns_publish(
        &self,
        secret: &[u8; 32],
        value_cid: &str,
        lifetime_hours: u64,
        network_sequence: Option<u64>,
    ) -> Result<String> {
        let name_bytes = ipns::ipns_name_bytes_from_secret(secret)?;
        let local_next = self
            .store
            .local_ipns_sequence(&name_bytes)
            .map(|seq| seq.map_or(0, |seq| seq.saturating_add(1)))?;
        let network_next = network_sequence.map_or(0, |seq| seq.saturating_add(1));
        let sequence = local_next.max(network_next);

        let value = format!(
            "/ipfs/{}",
            value_cid
                .trim_start_matches('/')
                .trim_start_matches("ipfs/")
        );
        let validity = ipns::validity_after_now(lifetime_hours);
        let record = ipns::create_record(secret, &value, validity, sequence, ipns::DEFAULT_TTL_NS)?;
        // Self-check: never persist a record that would not verify.
        ipns::verify_record(&name_bytes, &record, time::OffsetDateTime::now_utc())
            .context("newly created IPNS record failed verification")?;
        self.store.save_local_ipns(&name_bytes, &record)?;
        Ok(value)
    }

    /// Resolve an IPNS name from locally stored records.
    pub async fn resolve_ipns(&self, name: &str) -> Result<Option<String>> {
        let name_bytes = ipns::ipns_name_bytes(name)?;
        let Some(bytes) = self.store.load_local_ipns(&name_bytes)? else {
            return Ok(None);
        };
        let record = ipns::verify_record(&name_bytes, &bytes, time::OffsetDateTime::now_utc())?;
        Ok(Some(record.value))
    }

    /// The locally stored IPNS record sequence for `name`, if any.
    #[allow(dead_code)] // used to continue sequences across publishers
    pub fn local_ipns_sequence(&self, name: &str) -> Result<Option<u64>> {
        let name_bytes = ipns::ipns_name_bytes(name)?;
        self.store.local_ipns_sequence(&name_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ma-embedded-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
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

    #[tokio::test]
    async fn dag_put_get_round_trips_with_links() {
        let root = temp_root("dag");
        let node = EmbeddedNode::open(&root).unwrap();
        let value = TestNode {
            name: "room".into(),
            acl: TestLink {
                slash: "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku".into(),
            },
            count: 3,
            tags: vec!["a".into(), "b".into()],
        };
        let cid = node.dag_put(&value).await.unwrap();
        assert!(cid.starts_with("bafyrei"));
        let back: TestNode = node.dag_get(&cid).await.unwrap();
        assert_eq!(back, value);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn add_and_cat_round_trip() {
        let root = temp_root("cat");
        let node = EmbeddedNode::open(&root).unwrap();
        let cid = node
            .add_bytes(b"(define x 42)\n".to_vec(), false)
            .await
            .unwrap();
        // UnixFS dag-pb files keep Kubo's CIDv0 form.
        assert!(cid.starts_with("Qm"));
        let out = node.cat_bytes(&cid).await.unwrap();
        assert_eq!(out, b"(define x 42)\n");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn pin_add_and_update_track_roots() {
        let root = temp_root("pins");
        let node = EmbeddedNode::open(&root).unwrap();
        let old = node.dag_put(&serde_json::json!({"v": 1})).await.unwrap();
        let new = node.dag_put(&serde_json::json!({"v": 2})).await.unwrap();

        node.pin_add(&old).await.unwrap();
        assert_eq!(node.pins(), vec![old.clone()]);
        node.pin_update(&old, &new).await.unwrap();
        assert_eq!(node.pins(), vec![new.clone()]);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn gc_removes_unpinned_blocks() {
        let root = temp_root("gc");
        let node = EmbeddedNode::open(&root).unwrap();
        let kept = node
            .dag_put(&serde_json::json!({"v": "kept"}))
            .await
            .unwrap();
        let dropped = node
            .dag_put(&serde_json::json!({"v": "dropped"}))
            .await
            .unwrap();
        node.pin_add(&kept).await.unwrap();
        let removed = node.gc().unwrap();
        assert_eq!(removed, 1);
        assert!(node.dag_get::<serde_json::Value>(&kept).await.is_ok());
        assert!(node.dag_get::<serde_json::Value>(&dropped).await.is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ipns_publish_and_resolve_round_trip() {
        let root = temp_root("ipns");
        let node = EmbeddedNode::open(&root).unwrap();
        let secret = [7u8; 32];
        let cid = node.dag_put(&serde_json::json!({"doc": 1})).await.unwrap();

        let value = node.ipns_publish(&secret, &cid, 24, None).await.unwrap();
        assert_eq!(value, format!("/ipfs/{cid}"));

        let name = ma_core::ipns_from_secret(secret).unwrap();
        let resolved = node.resolve_ipns(&name).await.unwrap().unwrap();
        assert_eq!(resolved, value);
        assert_eq!(node.local_ipns_sequence(&name).unwrap(), Some(0));

        // Re-publishing bumps the sequence.
        let cid2 = node.dag_put(&serde_json::json!({"doc": 2})).await.unwrap();
        node.ipns_publish(&secret, &cid2, 24, None).await.unwrap();
        assert_eq!(node.local_ipns_sequence(&name).unwrap(), Some(1));

        // An external hint above our local sequence also wins.
        let cid3 = node.dag_put(&serde_json::json!({"doc": 3})).await.unwrap();
        node.ipns_publish(&secret, &cid3, 24, Some(41))
            .await
            .unwrap();
        assert_eq!(node.local_ipns_sequence(&name).unwrap(), Some(42));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn resolve_path_handles_ipfs_ipns_and_bare_cids() {
        let root = temp_root("resolve");
        let node = EmbeddedNode::open(&root).unwrap();
        let secret = [9u8; 32];
        let cid = node.dag_put(&serde_json::json!({"doc": 1})).await.unwrap();
        node.ipns_publish(&secret, &cid, 24, None).await.unwrap();
        let name = ma_core::ipns_from_secret(secret).unwrap();

        assert_eq!(node.resolve_path(&cid).await.unwrap(), cid);
        assert_eq!(
            node.resolve_path(&format!("/ipfs/{cid}")).await.unwrap(),
            cid
        );
        assert_eq!(
            node.resolve_path(&format!("/ipns/{name}")).await.unwrap(),
            cid
        );
    }

    #[test]
    fn dht_server_is_opt_in_and_serve_policy_is_pinned_only() {
        let limits = Limits::default();
        assert!(!limits.dht_server);
        assert!(limits.serve_pinned_only);
    }

    #[tokio::test]
    async fn serve_policy_serves_only_pinned_content() {
        let root = temp_root("serve");
        let node = EmbeddedNode::open(&root).unwrap();
        let cid = node.dag_put(&serde_json::json!({"v": 1})).await.unwrap();
        assert!(!node.is_servable(&cid));
        node.pin_add(&cid).await.unwrap();
        assert!(node.is_servable(&cid));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn store_quota_reclaims_unpinned_blocks() {
        let root = temp_root("quota-reclaim");
        let limits = Limits {
            max_store_bytes: 60,
            ..Limits::default()
        };
        let node = EmbeddedNode::open_with_limits(&root, limits).unwrap();
        let pinned = node.dag_put(&serde_json::json!({"v": 0})).await.unwrap();
        node.pin_add(&pinned).await.unwrap();

        let first = node
            .add_bytes(vec![1u8; 32], false)
            .await
            .expect("first unpinned block fits");
        let second = node
            .add_bytes(vec![2u8; 32], false)
            .await
            .expect("quota gc frees the first unpinned block");
        assert!(node.dag_get::<serde_json::Value>(&pinned).await.is_ok());
        assert!(node.cat_bytes(&first).await.is_err());
        assert_eq!(node.cat_bytes(&second).await.unwrap(), vec![2u8; 32]);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn store_quota_refuses_when_pinned_content_fills_it() {
        let root = temp_root("quota-full");
        let limits = Limits {
            max_store_bytes: 20,
            ..Limits::default()
        };
        let node = EmbeddedNode::open_with_limits(&root, limits).unwrap();
        let err = node.add_bytes(vec![1u8; 32], false).await.unwrap_err();
        assert!(err.to_string().contains("cache quota"), "{err}");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn pinned_content_is_exempt_from_cache_quota() {
        let root = temp_root("pinned-exempt");
        let limits = Limits {
            max_store_bytes: 100,
            ..Limits::default()
        };
        let node = EmbeddedNode::open_with_limits(&root, limits).unwrap();
        for byte in 0u8..3 {
            let data = vec![byte; 32];
            let cid = node
                .add_bytes(data.clone(), false)
                .await
                .unwrap_or_else(|err| panic!("pinned content must fit: {err}"));
            node.pin_add(&cid).await.unwrap();
            assert_eq!(node.cat_bytes(&cid).await.unwrap(), data);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn large_content_is_chunked_into_small_blocks() {
        let root = temp_root("chunked");
        let node = EmbeddedNode::open(&root).unwrap();
        // A 14 MiB behaviour wasm, like the ones the python actor runtime uses.
        let size = 14 * 1024 * 1024;
        let data: Vec<u8> = (0..size).map(|i: u32| (i % 251) as u8).collect();
        let cid = node.add_bytes(data.clone(), false).await.unwrap();
        assert_eq!(node.cat_bytes(&cid).await.unwrap(), data);

        // 14 MiB at 256 KiB chunks → 56 leaves + 1 root, every block small.
        let (blocks, largest) = block_stats(&root);
        assert_eq!(blocks, 57);
        assert!(largest < 300_000, "largest block was {largest} bytes");

        // Pinning the root keeps every leaf alive across GC and servable.
        node.pin_add(&cid).await.unwrap();
        assert!(node.is_servable(&cid));
        assert_eq!(node.gc().unwrap(), 0);
        assert_eq!(node.cat_bytes(&cid).await.unwrap(), data);
        let _ = fs::remove_dir_all(root);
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
