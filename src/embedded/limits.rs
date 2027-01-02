//! Resource limits for the embedded node.
//!
//! The embedded node is a *peer with its own data*, not an open IPFS host: the
//! swarm runs the Kademlia DHT in client mode unless `dht_server` is enabled,
//! answers Bitswap wants only for blocks reachable from its own pinned roots,
//! and bounds every piece of work it does for remote peers. The byte limits
//! here are **per block**, never per piece of content: files (behaviour wasm,
//! scheme sources) are chunked into 256 KiB `UnixFS` blocks, so a 14 MiB module
//! is ~56 small blocks plus a root and no limit caps content size.

/// Storage limits. Serving-rate limits (Bitswap and DHT) arrive with the
/// swarm that enforces them.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Quota for cached (unpinned) blocks on disk. Pinned content is the
    /// runtime's own data and is exempt; when the quota is hit, unreferenced
    /// blocks are garbage-collected first.
    pub max_store_bytes: u64,
    /// Maximum size of a single block accepted into the store. A sanity bound
    /// for untrusted blocks only; files are chunked well below it.
    pub max_store_block_bytes: u64,
    /// Run the Kademlia DHT in server mode. Off by default: a client only
    /// publishes its own records and providers and never answers inbound DHT
    /// queries or stores third-party records.
    pub dht_server: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_store_bytes: 256 * 1024 * 1024,
            max_store_block_bytes: 32 * 1024 * 1024,
            dht_server: false,
        }
    }
}
