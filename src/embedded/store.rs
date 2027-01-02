//! On-disk content store: multihash-addressed blocks, pins and local IPNS
//! records.
//!
//! Blocks are stored as flat files under `blocks/<xx>/<multihash-hex>`, where
//! the multihash is the full CID hash (sha2-256 for everything the runtime
//! writes). Pins are the recursive roots kept alive by `gc()`, stored one CID
//! per line in `pins`.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use cid::multihash::Multihash;
use cid::Cid;
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use super::limits::Limits;
use super::{ipns, unixfs};

/// DAG-CBOR multicodec.
pub const CODEC_DAG_CBOR: u64 = 0x71;

/// The sha2-256 multihash code used by every CID the runtime creates.
const MULTIHASH_SHA2_256: u64 = 0x12;

pub struct BlockStore {
    root: PathBuf,
    limits: Limits,
    pins: Mutex<BTreeSet<String>>,
    named_pins: Mutex<BTreeMap<String, String>>,
    used_bytes: Mutex<u64>,
}

impl BlockStore {
    pub fn open_with_limits(root: impl Into<PathBuf>, limits: Limits) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("blocks")).with_context(|| {
            format!("creating block directory {}", root.join("blocks").display())
        })?;
        fs::create_dir_all(root.join("ipns"))
            .with_context(|| format!("creating IPNS directory {}", root.join("ipns").display()))?;
        let pins = read_pin_file(&root)?;
        let named_pins = read_named_pin_file(&root)?;
        let used_bytes = block_dir_bytes(&root)?;
        Ok(Self {
            root,
            limits,
            pins: Mutex::new(pins),
            named_pins: Mutex::new(named_pins),
            used_bytes: Mutex::new(used_bytes),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Bytes currently occupied by blocks on disk.
    pub fn used_bytes(&self) -> u64 {
        *self.used_bytes.lock().expect("used-bytes lock poisoned")
    }

    fn block_path(&self, hash: &Multihash<64>) -> PathBuf {
        let hex = hex::encode(hash.to_bytes());
        let shard = hex.get(..2).unwrap_or("00");
        self.root.join("blocks").join(shard).join(hex)
    }

    fn write_block_file(&self, hash: &Multihash<64>, bytes: &[u8]) -> Result<()> {
        let path = self.block_path(hash);
        if path.exists() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating block shard {}", parent.display()))?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, bytes).with_context(|| format!("writing block {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("committing block {}", path.display()))?;
        {
            let mut used = self.used_bytes.lock().expect("used-bytes lock poisoned");
            *used = used.saturating_add(bytes.len() as u64);
        }
        Ok(())
    }

    /// Reserve room for a new block.
    ///
    /// The quota covers cached (unpinned) blocks. Content the runtime pins is
    /// its own data and is exempt, so the store can never refuse to hold the
    /// runtime's manifests, kinds, entities or multi-megabyte behaviour wasm
    /// because of cache pressure. When the budget is exceeded, unreferenced
    /// blocks are reclaimed first; after that only a single block larger than
    /// the whole quota can still fail.
    fn ensure_capacity(&self, incoming: u64) -> Result<()> {
        let limit = self.limits.max_store_bytes;
        if self.used_bytes().saturating_add(incoming) <= limit {
            return Ok(());
        }
        match self.gc() {
            Ok(removed) => debug!(
                removed,
                incoming, limit, "block store over quota: reclaimed unreferenced blocks"
            ),
            Err(error) => warn!(
                error = %format!("{error:#}"),
                incoming,
                limit,
                "block store gc failed while making room for a new block"
            ),
        }
        if incoming <= limit {
            return Ok(());
        }
        bail!("block of {incoming} bytes exceeds the {limit}-byte block store cache quota");
    }

    fn store_block(&self, bytes: &[u8], codec: u64) -> Result<String> {
        if bytes.len() as u64 > self.limits.max_store_block_bytes {
            bail!(
                "block of {} bytes exceeds the {}-byte store limit",
                bytes.len(),
                self.limits.max_store_block_bytes
            );
        }
        let digest = Sha256::digest(bytes);
        let hash = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &digest)
            .map_err(|e| anyhow!("failed to build multihash: {e}"))?;
        let cid = Cid::new_v1(codec, hash);
        if !self.block_path(&hash).exists() {
            self.ensure_capacity(bytes.len() as u64)?;
            self.write_block_file(&hash, bytes)?;
        }
        Ok(cid.to_string())
    }

    /// Store `bytes` under a CID with `codec` and return the CID string.
    pub fn put_block(&self, bytes: &[u8], codec: u64) -> Result<String> {
        self.store_block(bytes, codec)
    }

    /// Store a `dag-pb` block with `CIDv0` (sha2-256) and return its CID.
    fn store_dag_pb_v0(&self, block: &[u8]) -> Result<Cid> {
        if block.len() as u64 > self.limits.max_store_block_bytes {
            bail!(
                "UnixFS block of {} bytes exceeds the {}-byte store block limit",
                block.len(),
                self.limits.max_store_block_bytes
            );
        }
        let digest = Sha256::digest(block);
        let hash = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &digest)
            .map_err(|e| anyhow!("failed to build multihash: {e}"))?;
        let cid = Cid::new_v0(hash).map_err(|e| anyhow!("failed to build CIDv0: {e}"))?;
        if !self.block_path(&hash).exists() {
            self.ensure_capacity(block.len() as u64)?;
            self.write_block_file(&hash, block)?;
        }
        Ok(cid)
    }

    /// Store `bytes` as a `UnixFS` file, matching Kubo's default `ipfs add`
    /// profile (`dag-pb`, `CIDv0`, 256 KiB chunker).
    ///
    /// Content size is not bounded by the block limits: larger files are split
    /// into [`unixfs::CHUNK_SIZE`] leaves linked from a root node, so no single
    /// block grows with the content.
    pub fn put_unixfs_file(&self, bytes: &[u8]) -> Result<String> {
        if bytes.len() <= unixfs::CHUNK_SIZE {
            return Ok(self
                .store_dag_pb_v0(&unixfs::encode_file(bytes))?
                .to_string());
        }
        let mut links = Vec::new();
        for chunk in bytes.chunks(unixfs::CHUNK_SIZE) {
            let leaf_block = unixfs::encode_file(chunk);
            let leaf = self.store_dag_pb_v0(&leaf_block)?;
            links.push(unixfs::FileLink {
                hash: leaf.to_bytes(),
                tsize: leaf_block.len() as u64,
                filesize: chunk.len() as u64,
            });
        }
        let root_block = unixfs::encode_file_root(&links, bytes.len() as u64);
        Ok(self.store_dag_pb_v0(&root_block)?.to_string())
    }

    pub fn has_block(&self, cid: &Cid) -> bool {
        self.block_path(cid.hash()).exists()
    }

    /// Store `bytes` for a known `cid` after verifying that they hash to it.
    pub fn put_verified_block(&self, cid: &Cid, bytes: &[u8]) -> Result<()> {
        let digest = Sha256::digest(bytes);
        let actual_hash = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &digest)
            .map_err(|e| anyhow!("failed to build multihash: {e}"))?;
        if cid.hash().code() != MULTIHASH_SHA2_256 || cid.hash() != &actual_hash {
            let actual = Cid::new_v1(cid.codec(), actual_hash);
            bail!("block {cid} failed hash verification: content hashes to {actual}");
        }
        if bytes.len() as u64 > self.limits.max_store_block_bytes {
            bail!(
                "block of {} bytes exceeds the {}-byte store block limit",
                bytes.len(),
                self.limits.max_store_block_bytes
            );
        }
        if !self.block_path(cid.hash()).exists() {
            self.ensure_capacity(bytes.len() as u64)?;
            self.write_block_file(cid.hash(), bytes)?;
        }
        Ok(())
    }

    pub fn get_block(&self, cid: &Cid) -> Result<Vec<u8>> {
        let path = self.block_path(cid.hash());
        match fs::read(&path) {
            Ok(bytes) => Ok(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                bail!("block {cid} is not in the local block store")
            }
            Err(err) => {
                Err(err).with_context(|| format!("reading block {cid} from {}", path.display()))
            }
        }
    }

    /// Read a content-addressed value as raw bytes, resolving `UnixFS` files.
    pub fn cat(&self, cid: &Cid) -> Result<Vec<u8>> {
        let bytes = self.get_block(cid)?;
        match cid.codec() {
            unixfs::CODEC_DAG_PB => unixfs::read_file(&bytes, &mut |hash| {
                let child = Cid::try_from(hash)
                    .map_err(|e| anyhow!("invalid link CID in dag-pb node: {e}"))?;
                self.cat(&child)
            }),
            unixfs::CODEC_RAW | CODEC_DAG_CBOR => Ok(bytes),
            other => bail!("unsupported codec {other:#x} for cat"),
        }
    }

    // ── Pins ────────────────────────────────────────────────────────────────

    pub fn pin_add(&self, cid: &str) -> Result<()> {
        let parsed = Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))?;
        if !self.has_block(&parsed) {
            bail!("cannot pin {cid}: block is not in the local block store");
        }
        let (changed, snapshot) = {
            let mut pins = self.pins.lock().expect("pin lock poisoned");
            let changed = pins.insert(cid.to_string());
            (changed, pins.clone())
        };
        if changed {
            write_pin_file(&self.root, &snapshot)?;
            debug!(cid, "embedded pin added");
        }
        Ok(())
    }

    /// Replace `old` with `new` in the pin set, adding `new` if `old` was not
    /// pinned (matching Kubo's `pin/update` followed by `pin/add`).
    pub fn pin_update(&self, old: &str, new: &str) -> Result<()> {
        let parsed = Cid::try_from(new).with_context(|| format!("invalid CID {new:?}"))?;
        if !self.has_block(&parsed) {
            bail!("cannot pin {new}: block is not in the local block store");
        }
        let (changed, snapshot) = {
            let mut pins = self.pins.lock().expect("pin lock poisoned");
            let changed = pins.remove(old) | pins.insert(new.to_string());
            (changed, pins.clone())
        };
        if changed {
            write_pin_file(&self.root, &snapshot)?;
            debug!(old, new, "embedded pin updated");
        }
        Ok(())
    }

    pub fn pins(&self) -> Vec<String> {
        self.pins
            .lock()
            .expect("pin lock poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// Pin `cid` under `name`, replacing any previous CID pinned under the
    /// same name. Used for mutable documents such as DID documents, where
    /// each revision is a new CID and the previous one should stop being kept
    /// alive.
    pub fn pin_named(&self, name: &str, cid: &str) -> Result<()> {
        let parsed = Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))?;
        if !self.has_block(&parsed) {
            bail!("cannot pin {cid} as {name:?}: block is not in the local block store");
        }
        let (changed, snapshot) = {
            let mut named = self.named_pins.lock().expect("named-pin lock poisoned");
            let changed = named.get(name).map(String::as_str) != Some(cid);
            named.insert(name.to_string(), cid.to_string());
            (changed, named.clone())
        };
        if changed {
            write_named_pin_file(&self.root, &snapshot)?;
            debug!(name, cid, "embedded named pin set");
        }
        Ok(())
    }

    /// Remove every block not reachable from a pinned root. Returns the number
    /// of blocks deleted.
    pub fn gc(&self) -> Result<usize> {
        let reachable = self.reachable_from_pins();

        let mut removed = 0usize;
        let blocks_dir = self.root.join("blocks");
        for shard in fs::read_dir(&blocks_dir).context("reading blocks directory")? {
            let shard = shard.context("reading block shard")?;
            if !shard.path().is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path()).context("reading block shard")? {
                let entry = entry.context("reading block entry")?;
                let name = entry.file_name();
                let Some(hex_name) = name.to_str() else {
                    continue;
                };
                let Ok(raw) = hex::decode(hex_name) else {
                    continue;
                };
                let Ok(hash) = Multihash::<64>::from_bytes(&raw) else {
                    continue;
                };
                if !reachable.contains(&hash) {
                    fs::remove_file(entry.path()).context("removing unreferenced block")?;
                    removed += 1;
                }
            }
        }
        let used = block_dir_bytes(&self.root)?;
        *self.used_bytes.lock().expect("used-bytes lock poisoned") = used;
        if removed > 0 {
            debug!(removed, used, "embedded block store gc removed blocks");
        }
        Ok(removed)
    }

    /// Every block hash reachable from the pinned roots.
    fn reachable_from_pins(&self) -> HashSet<Multihash<64>> {
        let mut reachable: HashSet<Multihash<64>> = HashSet::new();
        let mut queue: VecDeque<Cid> = VecDeque::new();
        let named: Vec<String> = self
            .named_pins
            .lock()
            .expect("named-pin lock poisoned")
            .values()
            .cloned()
            .collect();
        let roots = self.pins().into_iter().chain(named);
        for root in roots {
            if let Ok(cid) = Cid::try_from(root.as_str()) {
                queue.push_back(cid);
            }
        }
        while let Some(cid) = queue.pop_front() {
            if !reachable.insert(*cid.hash()) {
                continue;
            }
            let Ok(bytes) = self.get_block(&cid) else {
                continue;
            };
            for child in child_cids(cid.codec(), &bytes) {
                queue.push_back(child);
            }
        }
        reachable
    }

    // ── Local IPNS records ──────────────────────────────────────────────────

    fn ipns_path(&self, name_bytes: &[u8]) -> PathBuf {
        let hex = hex::encode(name_bytes);
        // Keep the directory shallow: strip any leading path separators would
        // be impossible since hex is [0-9a-f]+.
        self.root.join("ipns").join(format!("{hex}.record"))
    }

    pub fn load_local_ipns(&self, name_bytes: &[u8]) -> Result<Option<Vec<u8>>> {
        let path = self.ipns_path(name_bytes);
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("reading IPNS record {}", path.display())),
        }
    }

    pub fn save_local_ipns(&self, name_bytes: &[u8], record: &[u8]) -> Result<()> {
        let path = self.ipns_path(name_bytes);
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, record)
            .with_context(|| format!("writing IPNS record {}", tmp.display()))?;
        fs::rename(&tmp, &path)
            .with_context(|| format!("committing IPNS record {}", path.display()))?;
        Ok(())
    }

    /// The sequence number of the locally stored record, if any and valid.
    pub fn local_ipns_sequence(&self, name_bytes: &[u8]) -> Result<Option<u64>> {
        let Some(bytes) = self.load_local_ipns(name_bytes)? else {
            return Ok(None);
        };
        let record = ipns::verify_record(name_bytes, &bytes, time::OffsetDateTime::now_utc())?;
        Ok(Some(record.sequence))
    }
}

pub(super) fn child_cids(codec: u64, bytes: &[u8]) -> Vec<Cid> {
    match codec {
        CODEC_DAG_CBOR => {
            serde_ipld_dagcbor::from_slice::<ipld_core::serde::ExtractLinks<64>>(bytes)
                .map_or_else(|_| Vec::new(), ipld_core::serde::ExtractLinks::into_vec)
        }
        unixfs::CODEC_DAG_PB => unixfs::decode_node(bytes).map_or_else(
            |_| Vec::new(),
            |(node, _)| {
                node.links
                    .iter()
                    .filter_map(|link| link.hash.as_deref())
                    .filter_map(|hash| Cid::try_from(hash).ok())
                    .collect()
            },
        ),
        _ => Vec::new(),
    }
}

fn block_dir_bytes(root: &Path) -> Result<u64> {
    let mut total = 0u64;
    let blocks_dir = root.join("blocks");
    if !blocks_dir.is_dir() {
        return Ok(0);
    }
    for shard in fs::read_dir(&blocks_dir).context("reading blocks directory")? {
        let shard = shard.context("reading block shard")?;
        if !shard.path().is_dir() {
            continue;
        }
        for entry in fs::read_dir(shard.path()).context("reading block shard")? {
            let entry = entry.context("reading block entry")?;
            total = total.saturating_add(entry.metadata().map_or(0, |meta| meta.len()));
        }
    }
    Ok(total)
}

fn read_pin_file(root: &Path) -> Result<BTreeSet<String>> {
    let path = root.join("pins");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading pin file {}", path.display()))
        }
    };
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect())
}

fn write_pin_file(root: &Path, pins: &BTreeSet<String>) -> Result<()> {
    let path = root.join("pins");
    let mut text = String::new();
    for pin in pins {
        text.push_str(pin);
        text.push('\n');
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).with_context(|| format!("writing pin file {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("committing pin file {}", path.display()))?;
    Ok(())
}

fn read_named_pin_file(root: &Path) -> Result<BTreeMap<String, String>> {
    let path = root.join("named_pins");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading named pin file {}", path.display()))
        }
    };
    let mut named = BTreeMap::new();
    for line in text.lines() {
        if let Some((name, cid)) = line.split_once('\t') {
            named.insert(name.to_string(), cid.to_string());
        }
    }
    Ok(named)
}

fn write_named_pin_file(root: &Path, named: &BTreeMap<String, String>) -> Result<()> {
    let path = root.join("named_pins");
    let mut text = String::new();
    for (name, cid) in named {
        text.push_str(name);
        text.push('\t');
        text.push_str(cid);
        text.push('\n');
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).with_context(|| format!("writing named pin file {}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .with_context(|| format!("committing named pin file {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ma-embedded-store-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn put_and_get_dag_cbor_round_trip() {
        let root = temp_root("roundtrip");
        let store = BlockStore::open_with_limits(&root, Limits::default()).unwrap();
        let bytes = b"\xa0";
        let cid = store.put_block(bytes, CODEC_DAG_CBOR).unwrap();
        assert!(cid.starts_with("bafyrei"));
        let parsed = Cid::try_from(cid.as_str()).unwrap();
        assert_eq!(store.get_block(&parsed).unwrap(), bytes);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn identical_content_has_identical_cid() {
        let root = temp_root("dedupe");
        let store = BlockStore::open_with_limits(&root, Limits::default()).unwrap();
        let a = store.put_block(b"same", CODEC_DAG_CBOR).unwrap();
        let b = store.put_unixfs_file(b"same").unwrap();
        let c = store.put_unixfs_file(b"same").unwrap();
        assert_ne!(a, b);
        assert_eq!(b, c);
        let _ = fs::remove_dir_all(root);
    }
}
