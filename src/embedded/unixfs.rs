//! Minimal `UnixFS` (`dag-pb`) support.
//!
//! The runtime stores behaviour files (wasm modules, scheme sources) with
//! Kubo's `add`, which produces `dag-pb` `UnixFS` files (`CIDv0` for the
//! default profile). The embedded node writes the same profile: files up to
//! [`CHUNK_SIZE`] become a single inline `File` node, larger files are split
//! into [`CHUNK_SIZE`] leaves linked from a root `File` node. That keeps every
//! block small regardless of content size, and stays readable by `ipfs cat`
//! and every gateway. The reader accepts both forms, including content added
//! by Kubo.

use anyhow::{anyhow, bail, Result};
use prost::Message;

/// `raw` multicodec: an opaque block, its bytes are the content.
pub const CODEC_RAW: u64 = 0x55;
/// `dag-pb` multicodec: protobuf IPLD node, used by `UnixFS`.
pub const CODEC_DAG_PB: u64 = 0x70;
/// Kubo's default fixed chunker size: 256 KiB.
pub const CHUNK_SIZE: usize = 262_144;

const UNIXFS_RAW: u64 = 0;
const UNIXFS_DIRECTORY: u64 = 1;
const UNIXFS_FILE: u64 = 2;
const UNIXFS_HAMT_SHARD: u64 = 5;

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PbNode {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub data: Option<Vec<u8>>,
    #[prost(message, repeated, tag = "2")]
    pub links: Vec<PbLink>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PbLink {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub hash: Option<Vec<u8>>,
    #[prost(string, optional, tag = "2")]
    pub name: Option<String>,
    #[prost(uint64, optional, tag = "3")]
    pub tsize: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct UnixFsData {
    #[prost(uint64, optional, tag = "1")]
    pub r#type: Option<u64>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub data: Option<Vec<u8>>,
    #[prost(uint64, optional, tag = "3")]
    pub filesize: Option<u64>,
    #[prost(uint64, repeated, tag = "4")]
    pub blocksizes: Vec<u64>,
    #[prost(uint64, optional, tag = "5")]
    pub hash_type: Option<u64>,
    #[prost(uint64, optional, tag = "6")]
    pub fanout: Option<u64>,
    #[prost(uint32, optional, tag = "7")]
    pub mode: Option<u32>,
    #[prost(message, optional, tag = "8")]
    pub mtime: Option<UnixFsTime>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct UnixFsTime {
    #[prost(int64, optional, tag = "1")]
    pub seconds: Option<i64>,
    #[prost(fixed32, optional, tag = "2")]
    pub nanos: Option<u32>,
}

/// Encode a file as a single-chunk `UnixFS` `dag-pb` block.
///
/// This mirrors Kubo's default `ipfs add` profile for a file smaller than the
/// 256 KiB chunker: a `PBNode` with no links whose `Data` is a `UnixFS` `File`
/// message carrying the content inline and its size.
pub fn encode_file(data: &[u8]) -> Vec<u8> {
    let unixfs = UnixFsData {
        r#type: Some(UNIXFS_FILE),
        data: Some(data.to_vec()),
        filesize: Some(data.len() as u64),
        ..UnixFsData::default()
    };
    let node = PbNode {
        data: Some(unixfs.encode_to_vec()),
        links: Vec::new(),
    };
    node.encode_to_vec()
}

/// A child link for a chunked `UnixFS` file root.
pub struct FileLink {
    /// Child CID bytes (for `CIDv0` children this is the raw multihash).
    pub hash: Vec<u8>,
    /// Total size of the child block in bytes (the dag-pb `tsize` field).
    pub tsize: u64,
    /// Size of the file content contributed by the child.
    pub filesize: u64,
}

/// Encode a parent `UnixFS` `File` node linking `links` in order.
///
/// Mirrors Kubo's default profile for files larger than the chunker: no inline
/// data, `filesize` for the whole file and `blocksizes` per child, with one
/// link per chunk.
pub fn encode_file_root(links: &[FileLink], filesize: u64) -> Vec<u8> {
    let unixfs = UnixFsData {
        r#type: Some(UNIXFS_FILE),
        filesize: Some(filesize),
        blocksizes: links.iter().map(|link| link.filesize).collect(),
        ..UnixFsData::default()
    };
    let node = PbNode {
        data: Some(unixfs.encode_to_vec()),
        links: links
            .iter()
            .map(|link| PbLink {
                hash: Some(link.hash.clone()),
                name: Some(String::new()),
                tsize: Some(link.tsize),
            })
            .collect(),
    };
    node.encode_to_vec()
}

/// Decode the `dag-pb` node and its `UnixFS` header.
pub fn decode_node(block: &[u8]) -> Result<(PbNode, UnixFsData)> {
    let node = PbNode::decode(block).map_err(|e| anyhow!("invalid dag-pb node: {e}"))?;
    let data = node
        .data
        .as_deref()
        .ok_or_else(|| anyhow!("dag-pb node has no UnixFS data"))?;
    let unixfs =
        UnixFsData::decode(data).map_err(|e| anyhow!("invalid UnixFS data message: {e}"))?;
    Ok((node, unixfs))
}

/// The `UnixFS` type of a decoded node.
pub fn node_kind(unixfs: &UnixFsData) -> u64 {
    unixfs.r#type.unwrap_or(UNIXFS_RAW)
}

/// Resolve a `UnixFS` file or raw node to its bytes, recursively following
/// child links in order.
///
/// `load` reads a child block by CID bytes (a raw multihash for `CIDv0` links,
/// CID bytes otherwise). Returns an error for directories and `HAMT` shards,
/// which the content model does not write.
pub fn read_file<F>(block: &[u8], load: &mut F) -> Result<Vec<u8>>
where
    F: FnMut(&[u8]) -> Result<Vec<u8>>,
{
    let (node, unixfs) = decode_node(block)?;
    match node_kind(&unixfs) {
        UNIXFS_RAW | UNIXFS_FILE => {
            let mut out = unixfs.data.clone().unwrap_or_default();
            for link in &node.links {
                let hash = link
                    .hash
                    .as_deref()
                    .ok_or_else(|| anyhow!("dag-pb link has no hash"))?;
                out.extend_from_slice(&load(hash)?);
            }
            Ok(out)
        }
        UNIXFS_HAMT_SHARD => bail!("UnsupportedUnixFs: HAMT-sharded directory is not a file"),
        other => bail!("UnsupportedUnixFs: unsupported UnixFS node type {other}"),
    }
}

/// Look up `name` in a `UnixFS` directory node and return its child link bytes.
///
/// Returns `Ok(None)` when the directory has no such entry. Files are not
/// directories, and `HAMT` shards are unsupported.
pub fn directory_entry(block: &[u8], name: &str) -> Result<Option<Vec<u8>>> {
    let (node, unixfs) = decode_node(block)?;
    match node_kind(&unixfs) {
        UNIXFS_DIRECTORY => Ok(node
            .links
            .into_iter()
            .find(|link| link.name.as_deref() == Some(name))
            .and_then(|link| link.hash)),
        UNIXFS_HAMT_SHARD => {
            bail!("UnsupportedUnixFs: HAMT-sharded directory entry lookup is not supported")
        }
        other => bail!("UnsupportedUnixFs: expected a directory node, got type {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_chunk_file_round_trips() {
        let data = b"(define (on-message msg) msg)\n";
        let block = encode_file(data);
        let out = read_file(&block, &mut |_| bail!("no links expected")).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn directory_entry_finds_named_child_and_rejects_files() {
        let node = PbNode {
            data: Some(
                UnixFsData {
                    r#type: Some(UNIXFS_DIRECTORY),
                    ..UnixFsData::default()
                }
                .encode_to_vec(),
            ),
            links: vec![PbLink {
                hash: Some(b"child-cid".to_vec()),
                name: Some("index.html".to_string()),
                tsize: Some(1),
            }],
        };
        let block = node.encode_to_vec();
        assert_eq!(
            directory_entry(&block, "index.html").unwrap().as_deref(),
            Some(&b"child-cid"[..])
        );
        assert!(directory_entry(&block, "missing.js").unwrap().is_none());

        let file = encode_file(b"content");
        let error = directory_entry(&file, "index.html")
            .unwrap_err()
            .to_string();
        assert!(error.contains("expected a directory node"), "{error}");
    }

    #[test]
    fn chunked_file_concatenates_links_in_order() {
        let first = encode_file(b"hello ");
        let second = encode_file(b"world");
        let parent_unixfs = UnixFsData {
            r#type: Some(UNIXFS_FILE),
            filesize: Some(11),
            blocksizes: vec![6, 5],
            ..UnixFsData::default()
        };
        let parent = PbNode {
            data: Some(parent_unixfs.encode_to_vec()),
            links: vec![
                PbLink {
                    hash: Some(b"child-0".to_vec()),
                    name: Some(String::new()),
                    tsize: Some(first.len() as u64),
                },
                PbLink {
                    hash: Some(b"child-1".to_vec()),
                    name: Some(String::new()),
                    tsize: Some(second.len() as u64),
                },
            ],
        };
        let block = parent.encode_to_vec();
        let out = read_file(&block, &mut |hash| match hash {
            b"child-0" => read_file(&first, &mut |_| bail!("leaf")),
            b"child-1" => read_file(&second, &mut |_| bail!("leaf")),
            _ => bail!("unexpected child"),
        })
        .unwrap();
        assert_eq!(out, b"hello world");
    }
}
