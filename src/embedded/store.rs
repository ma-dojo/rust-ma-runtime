//! On-disk content store: multihash-addressed blocks, pins and local IPNS
//! records.
//!
//! Blocks are stored as flat files under `blocks/<xx>/<multihash-hex>`, where
//! the multihash is the full CID hash (sha2-256 for everything the runtime
//! writes). Pins are the recursive roots kept alive by `gc()`, stored one CID
//! per line in `pins`.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use cid::multihash::Multihash;
use cid::Cid;
use sha2::{Digest, Sha256};

use super::{ipns, unixfs};

/// DAG-CBOR multicodec.
pub const CODEC_DAG_CBOR: u64 = 0x71;

/// The sha2-256 multihash code used by every CID the runtime creates.
const MULTIHASH_SHA2_256: u64 = 0x12;

pub struct BlockStore {
    root: PathBuf,
    pins: Mutex<BTreeSet<String>>,
}

impl BlockStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("blocks")).with_context(|| {
            format!("creating block directory {}", root.join("blocks").display())
        })?;
        fs::create_dir_all(root.join("ipns"))
            .with_context(|| format!("creating IPNS directory {}", root.join("ipns").display()))?;
        let pins = read_pin_file(&root)?;
        Ok(Self {
            root,
            pins: Mutex::new(pins),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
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
        Ok(())
    }

    /// Store `bytes` under a CID with `codec` and return the CID string.
    pub fn put_block(&self, bytes: &[u8], codec: u64) -> Result<String> {
        let digest = Sha256::digest(bytes);
        let hash = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &digest)
            .map_err(|e| anyhow!("failed to build multihash: {e}"))?;
        let cid = Cid::new_v1(codec, hash);
        self.write_block_file(&hash, bytes)?;
        Ok(cid.to_string())
    }

    /// Store `bytes` as a `UnixFS` file, matching Kubo's default `ipfs add`
    /// profile (`dag-pb`, `CIDv0`).
    pub fn put_unixfs_file(&self, bytes: &[u8]) -> Result<String> {
        let block = unixfs::encode_file(bytes);
        let digest = Sha256::digest(&block);
        let hash = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &digest)
            .map_err(|e| anyhow!("failed to build multihash: {e}"))?;
        let cid = Cid::new_v0(hash).map_err(|e| anyhow!("failed to build CIDv0: {e}"))?;
        self.write_block_file(&hash, &block)?;
        Ok(cid.to_string())
    }

    pub fn has_block(&self, cid: &Cid) -> bool {
        self.block_path(cid.hash()).exists()
    }

    pub fn get_block(&self, cid: &Cid) -> Result<Vec<u8>> {
        let path = self.block_path(cid.hash());
        fs::read(&path).with_context(|| format!("block {cid} is not in the local block store"))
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

    /// Remove every block not reachable from a pinned root. Returns the number
    /// of blocks deleted.
    pub fn gc(&self) -> Result<usize> {
        let roots = self.pins();
        let mut reachable: HashSet<Multihash<64>> = HashSet::new();
        let mut queue: VecDeque<Cid> = VecDeque::new();
        for root in &roots {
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
        Ok(removed)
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
        let store = BlockStore::open(&root).unwrap();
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
        let store = BlockStore::open(&root).unwrap();
        let a = store.put_block(b"same", CODEC_DAG_CBOR).unwrap();
        let b = store.put_unixfs_file(b"same").unwrap();
        let c = store.put_unixfs_file(b"same").unwrap();
        assert_ne!(a, b);
        assert_eq!(b, c);
        let _ = fs::remove_dir_all(root);
    }
}
