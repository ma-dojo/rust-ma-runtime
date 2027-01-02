//! On-disk content store: multihash-addressed blocks, pins and local IPNS
//! records.
//!
//! Blocks are stored as flat files under `blocks/<xx>/<multihash-hex>`, where
//! the multihash is the full CID hash (sha2-256 for everything the runtime
//! writes). Pins are the recursive roots kept alive by `gc()`, stored one CID
//! per line in `pins`.
//!
//! Several runtimes on one machine may share this directory, like one Kubo
//! repo: blocks are content-addressed and immutable, so they need no
//! coordination, but the pin files and the reachability walk in `gc()` are
//! whole-store state and run under an exclusive lock on `lock`.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use cid::multihash::Multihash;
use cid::Cid;
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use super::limits::Limits;
use super::{ipns, unixfs};
use crate::i18n;

/// DAG-CBOR multicodec.
pub const CODEC_DAG_CBOR: u64 = 0x71;

/// The sha2-256 multihash code used by every CID the runtime creates.
pub(super) const MULTIHASH_SHA2_256: u64 = 0x12;

pub struct BlockStore {
    root: PathBuf,
    limits: Limits,
    pins: Mutex<BTreeSet<String>>,
    named_pins: Mutex<BTreeMap<String, String>>,
    used_bytes: Mutex<u64>,
    /// Blocks reachable from the pinned roots, computed on demand and
    /// invalidated whenever the pin set changes.
    reachable_cache: Mutex<Option<HashSet<Multihash<64>>>>,
}

impl BlockStore {
    pub fn open(root: impl Into<PathBuf>, limits: Limits) -> Result<Self> {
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
            reachable_cache: Mutex::new(None),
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

    /// Hold the store's exclusive cross-process lock for the returned guard.
    ///
    /// Releasing is dropping the file. Used for every read-modify-write of the
    /// pin files and for `gc()`, so two runtimes sharing the directory cannot
    /// drop each other's pins or collect each other's pinned content.
    fn lock_store(&self) -> Result<fs::File> {
        let path = self.root.join("lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening store lock {}", path.display()))?;
        file.lock()
            .with_context(|| format!("locking block store {}", self.root.display()))?;
        Ok(file)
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
        // Blocks are shared between runtimes, so two of them can write the same
        // content at once; a per-process temp name keeps their writes apart.
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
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
                incoming,
                limit,
                "{}",
                i18n::t("embedded-store-quota-reclaimed")
            ),
            Err(error) => warn!(
                error = %format!("{error:#}"),
                incoming,
                limit,
                "{}",
                i18n::t("embedded-store-gc-failed")
            ),
        }
        if incoming <= limit {
            return Ok(());
        }
        bail!("block of {incoming} bytes exceeds the {limit}-byte block store cache quota");
    }

    /// Write `bytes` as a block under its sha2-256 multihash, deduplicating
    /// by content. Returns the multihash; enforces the block-size limit and
    /// the cache quota.
    fn write_content(&self, bytes: &[u8]) -> Result<Multihash<64>> {
        if bytes.len() as u64 > self.limits.max_store_block_bytes {
            bail!(
                "block of {} bytes exceeds the {}-byte store block limit",
                bytes.len(),
                self.limits.max_store_block_bytes
            );
        }
        let digest = Sha256::digest(bytes);
        let hash = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &digest)
            .map_err(|e| anyhow!("failed to build multihash: {e}"))?;
        if !self.block_path(&hash).exists() {
            self.ensure_capacity(bytes.len() as u64)?;
            self.write_block_file(&hash, bytes)?;
            // A newly stored block may be a link beneath a pinned root, so the
            // cached set of content this node serves is no longer complete.
            self.invalidate_reachable();
        }
        Ok(hash)
    }

    /// Store a block fetched from an IPFS peer after checking that its bytes
    /// hash to the CID's multihash. Fetched blocks are cached, never pinned.
    pub fn put_fetched_block(&self, cid: &Cid, bytes: &[u8]) -> Result<()> {
        if cid.hash().code() != MULTIHASH_SHA2_256 {
            bail!(
                "cannot store block {cid}: unsupported multihash code {:#x}, only sha2-256 is supported",
                cid.hash().code()
            );
        }
        if Sha256::digest(bytes).as_slice() != cid.hash().digest() {
            bail!("refusing to store block {cid}: its sha2-256 does not match the CID");
        }
        self.write_content(bytes)?;
        Ok(())
    }

    /// Store `bytes` under a CID with `codec` and return the CID string.
    pub fn put_block(&self, bytes: &[u8], codec: u64) -> Result<String> {
        let hash = self.write_content(bytes)?;
        Ok(Cid::new_v1(codec, hash).to_string())
    }

    /// Store a `dag-pb` block with `CIDv0` (sha2-256) and return its CID.
    fn store_dag_pb_v0(&self, block: &[u8]) -> Result<Cid> {
        let hash = self.write_content(block)?;
        Cid::new_v0(hash).map_err(|e| anyhow!("failed to build CIDv0: {e}"))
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

    /// Whether `cid` is reachable from the pinned roots. Only pinned content is
    /// offered to IPFS peers; cached blocks fetched for foreign lookups are
    /// never served.
    pub fn is_served(&self, cid: &Cid) -> bool {
        let mut cache = self
            .reachable_cache
            .lock()
            .expect("reachable cache lock poisoned");
        if cache.is_none() {
            *cache = Some(self.reachable_from_pins());
        }
        cache
            .as_ref()
            .is_some_and(|reachable| reachable.contains(cid.hash()))
    }

    fn invalidate_reachable(&self) {
        *self
            .reachable_cache
            .lock()
            .expect("reachable cache lock poisoned") = None;
    }

    // ── Pins ────────────────────────────────────────────────────────────────

    pub fn pin_add(&self, cid: &str) -> Result<()> {
        let _lock = self.lock_store()?;
        self.require_stored(cid)?;
        let mut pins = read_pin_file(&self.root)?;
        if pins.insert(cid.to_string()) {
            write_pin_file(&self.root, &pins)?;
            debug!(%cid, "{}", i18n::t("embedded-pin-updated"));
        }
        self.replace_pins(pins);
        Ok(())
    }

    /// Replace `old` with `new` in the pin set, adding `new` if `old` was not
    /// pinned (matching Kubo's `pin/update` followed by `pin/add`).
    pub fn pin_update(&self, old: &str, new: &str) -> Result<()> {
        let _lock = self.lock_store()?;
        self.require_stored(new)?;
        let mut pins = read_pin_file(&self.root)?;
        if pins.remove(old) | pins.insert(new.to_string()) {
            write_pin_file(&self.root, &pins)?;
            debug!(%old, %new, "{}", i18n::t("embedded-pin-updated"));
        }
        self.replace_pins(pins);
        Ok(())
    }

    /// Adopt a freshly read pin set and drop the cached reachability.
    fn replace_pins(&self, pins: BTreeSet<String>) {
        *self.pins.lock().expect("pin lock poisoned") = pins;
        self.invalidate_reachable();
    }

    /// Adopt a freshly read named-pin set and drop the cached reachability.
    fn replace_named_pins(&self, named: BTreeMap<String, String>) {
        *self.named_pins.lock().expect("named-pin lock poisoned") = named;
        self.invalidate_reachable();
    }

    pub fn pins(&self) -> Vec<String> {
        self.pins
            .lock()
            .expect("pin lock poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// Every pinned root CID: the unnamed pin set plus the named pins.
    pub fn pinned_roots(&self) -> Vec<String> {
        let mut roots = self.pins();
        let named: Vec<String> = self
            .named_pins
            .lock()
            .expect("named-pin lock poisoned")
            .values()
            .cloned()
            .collect();
        for cid in named {
            if !roots.contains(&cid) {
                roots.push(cid);
            }
        }
        roots
    }

    /// Pin `cid` under `name`, replacing any previous CID pinned under the
    /// same name. Used for mutable documents such as DID documents, where
    /// each revision is a new CID and the previous one should stop being kept
    /// alive.
    pub fn pin_named(&self, name: &str, cid: &str) -> Result<()> {
        let _lock = self.lock_store()?;
        self.require_stored(cid)?;
        let mut named = read_named_pin_file(&self.root)?;
        if named.get(name).map(String::as_str) != Some(cid) {
            named.insert(name.to_string(), cid.to_string());
            write_named_pin_file(&self.root, &named)?;
            debug!(%name, %cid, "{}", i18n::t("embedded-pin-updated"));
        }
        self.replace_named_pins(named);
        Ok(())
    }

    /// Only blocks that are already stored can be pinned.
    fn require_stored(&self, cid: &str) -> Result<()> {
        let parsed = Cid::try_from(cid).with_context(|| format!("invalid CID {cid:?}"))?;
        if !self.has_block(&parsed) {
            bail!("cannot pin {cid}: block is not in the local block store");
        }
        Ok(())
    }

    /// Remove every block not reachable from a pinned root. Returns the number
    /// of blocks deleted.
    pub fn gc(&self) -> Result<usize> {
        let _lock = self.lock_store()?;
        // Re-read the pin files: another runtime sharing this directory may
        // have pinned content since this one opened the store.
        self.replace_pins(read_pin_file(&self.root)?);
        self.replace_named_pins(read_named_pin_file(&self.root)?);
        let reachable = self.reachable_from_pins();
        let mut removed = 0usize;
        for path in block_paths(&self.root)? {
            let Some(hex_name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(raw) = hex::decode(hex_name) else {
                continue;
            };
            let Ok(hash) = Multihash::<64>::from_bytes(&raw) else {
                continue;
            };
            if !reachable.contains(&hash) {
                fs::remove_file(&path).context("removing unreferenced block")?;
                removed += 1;
            }
        }
        let used = block_dir_bytes(&self.root)?;
        *self.used_bytes.lock().expect("used-bytes lock poisoned") = used;
        self.invalidate_reachable();
        if removed > 0 {
            debug!(removed, used, "{}", i18n::t("embedded-gc-removed"));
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

fn child_cids(codec: u64, bytes: &[u8]) -> Vec<Cid> {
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

/// Every block file under `blocks/`, shard directories flattened.
fn block_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let blocks_dir = root.join("blocks");
    if !blocks_dir.is_dir() {
        return Ok(paths);
    }
    for shard in fs::read_dir(&blocks_dir).context("reading blocks directory")? {
        let shard = shard.context("reading block shard")?;
        if !shard.path().is_dir() {
            continue;
        }
        for entry in fs::read_dir(shard.path()).context("reading block shard")? {
            paths.push(entry.context("reading block entry")?.path());
        }
    }
    Ok(paths)
}

fn block_dir_bytes(root: &Path) -> Result<u64> {
    let mut total = 0u64;
    for path in block_paths(root)? {
        total = total.saturating_add(fs::metadata(&path).map_or(0, |meta| meta.len()));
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
    use crate::embedded::temp_root;

    #[test]
    fn put_and_get_dag_cbor_round_trip() {
        let root = temp_root("roundtrip");
        let store = BlockStore::open(&root, Limits::default()).unwrap();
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
        let store = BlockStore::open(&root, Limits::default()).unwrap();
        let a = store.put_block(b"same", CODEC_DAG_CBOR).unwrap();
        let b = store.put_unixfs_file(b"same").unwrap();
        let c = store.put_unixfs_file(b"same").unwrap();
        assert_ne!(a, b);
        assert_eq!(b, c);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pinned_roots_include_unnamed_and_named_pins() {
        let root = temp_root("pinned-roots");
        let store = BlockStore::open(&root, Limits::default()).unwrap();
        let plain = store.put_block(b"plain", CODEC_DAG_CBOR).unwrap();
        let named = store.put_block(b"named", CODEC_DAG_CBOR).unwrap();
        store.pin_add(&plain).unwrap();
        store.pin_named("doc", &named).unwrap();
        let roots = store.pinned_roots();
        assert!(roots.contains(&plain));
        assert!(roots.contains(&named));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stores_sharing_a_directory_keep_each_others_pins() {
        let root = temp_root("shared");
        let first = BlockStore::open(&root, Limits::default()).unwrap();
        let second = BlockStore::open(&root, Limits::default()).unwrap();
        let pinned_by_first = first.put_block(b"first", CODEC_DAG_CBOR).unwrap();
        let pinned_by_second = second.put_block(b"second", CODEC_DAG_CBOR).unwrap();
        first.pin_add(&pinned_by_first).unwrap();
        second.pin_add(&pinned_by_second).unwrap();
        first.gc().unwrap();
        for cid in [pinned_by_first, pinned_by_second] {
            let parsed = Cid::try_from(cid.as_str()).unwrap();
            assert!(first.has_block(&parsed), "gc dropped {cid}");
        }
        assert_eq!(first.pins().len(), 2);
        let _ = fs::remove_dir_all(root);
    }
}
