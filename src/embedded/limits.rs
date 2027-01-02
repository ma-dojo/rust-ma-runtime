//! Resource limits and participation policy for the embedded node.
//!
//! The embedded node is a *peer with its own data*, not an open IPFS host: by
//! default it runs the DHT in client mode, answers Bitswap wants only for
//! blocks reachable from its own pinned roots, and bounds every piece of work
//! it does for remote peers. The network layer (swarm, Bitswap, DHT) enforces
//! the rate limits; the store enforces the storage limits today.

/// Conservative defaults, tuned for a laptop or phone rather than a server.
///
/// All byte limits are **per block**, never per piece of content: files
/// (behaviour wasm, scheme sources) are chunked into 256 KiB `UnixFS` blocks,
/// so a 14 MiB module is ~56 small blocks plus a root, and the size limits
/// below never cap how large content may be.
#[derive(Clone, Debug)]
#[allow(dead_code)] // network-side limits are enforced by the swarm in the next commit
pub struct Limits {
    /// Quota for cached (unpinned) blocks on disk. Pinned content is the
    /// runtime's own data and is exempt; when the quota is hit, unreferenced
    /// blocks are garbage-collected first.
    pub max_store_bytes: u64,
    /// Maximum size of a single block accepted into the store. A sanity bound
    /// for untrusted blocks only; files are chunked well below it.
    pub max_store_block_bytes: u64,
    /// Maximum size of a single block served to a remote peer over Bitswap
    /// (anti-amplification). Content chunking means this never limits content
    /// size.
    pub max_served_block_bytes: u64,
    /// Serve only blocks reachable from pinned roots (default) instead of any
    /// block that happens to sit in the store.
    pub serve_pinned_only: bool,
    /// Run the Kademlia DHT in server mode. Off by default: a client only
    /// publishes its own records and providers and never answers inbound DHT
    /// queries or stores third-party records.
    pub dht_server: bool,
    /// Concurrent block serves across all peers.
    pub bitswap_max_concurrent_serves: usize,
    /// Concurrent block serves per peer.
    pub bitswap_max_serves_per_peer: usize,
    /// Maximum wants accepted from a single Bitswap wantlist message.
    pub bitswap_max_wantlist: usize,
    /// Sustained block-serve rate per peer.
    pub bitswap_blocks_per_sec_per_peer: u32,
    /// Global egress budget for block serving, in bytes per second.
    pub bitswap_egress_bytes_per_sec: u64,
    /// Concurrent outbound DHT lookups.
    pub dht_max_concurrent_lookups: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_store_bytes: 256 * 1024 * 1024,
            max_store_block_bytes: 32 * 1024 * 1024,
            max_served_block_bytes: 4 * 1024 * 1024,
            serve_pinned_only: true,
            dht_server: false,
            bitswap_max_concurrent_serves: 64,
            bitswap_max_serves_per_peer: 8,
            bitswap_max_wantlist: 128,
            bitswap_blocks_per_sec_per_peer: 20,
            bitswap_egress_bytes_per_sec: 1024 * 1024,
            dht_max_concurrent_lookups: 8,
        }
    }
}
