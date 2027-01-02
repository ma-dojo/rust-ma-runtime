//! Embedded libp2p network: Bitswap block exchange and Kademlia DHT records.
//!
//! This is an ordinary IPFS peer speaking the standard wire protocols
//! (`/ipfs/kad/1.0.0`, `/ipfs/bitswap/1.2.0`). It never talks to Kubo's RPC
//! API: missing blocks and IPNS records are fetched from peers on the IPFS
//! network, and the local store answers Bitswap requests for the content this
//! node pins.
//!
//! Bitswap messages travel on one stream per *message*, in both directions:
//! a wantlist is sent on a stream we open, and go-bitswap (Kubo) answers with
//! blocks on a new stream it opens back to us. Inbound streams are therefore
//! demultiplexed into pending wants and wantlist replies.
//!
//! The DHT runs in client mode by default (`ipfs_dht_mode: client`): it
//! publishes this node's own IPNS records and provider announcements, and asks
//! other nodes for records and providers, but does not accept inbound DHT
//! queries or store third-party records. `ipfs_dht_mode: server` opts in
//! to answering DHT queries. Local peers on the same network are also found
//! with mDNS and dialled directly. A node behind NAT has no address any peer
//! can dial, so it reserves a slot on a circuit relay server it learns about
//! through the DHT and announces the resulting `/p2p-circuit` address, the way
//! Kubo's auto-relay does: no port forwarding is needed for a remote peer or a
//! pinning service to reach it. Once a relayed connection is up, `DCUtR` tries to
//! upgrade it to a direct one.

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use cid::multihash::Multihash;
use cid::Cid;
use libp2p::core::transport::ListenerId;
use libp2p::core::ConnectedPoint;
use libp2p::futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::futures::StreamExt;
use libp2p::identify;
use libp2p::identity::Keypair;
use libp2p::kad::store::RecordStore;
use libp2p::kad::{self, store::MemoryStore, Quorum, Record};
use libp2p::mdns;
use libp2p::multiaddr::Protocol;
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{dcutr, relay, Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder};
use libp2p_stream::{Control, IncomingStreams};
use prost::Message as _;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::store::{BlockStore, MULTIHASH_SHA2_256};
use crate::i18n;

const KAD_PROTOCOL: StreamProtocol = StreamProtocol::new("/ipfs/kad/1.0.0");
const BITSWAP_PROTOCOL: StreamProtocol = StreamProtocol::new("/ipfs/bitswap/1.2.0");
const IDENTIFY_PROTOCOL: &str = "/ipfs/id/1.0.0";

/// Largest Kademlia packet this node accepts. `libp2p-kad` defaults to 16 KiB,
/// but the go-libp2p peers that make up the public DHT (Kubo) answer
/// `FIND_NODE` with 20-140 KiB replies, which the default rejects outright and
/// leaves every query unable to reach the close group. A 1 MiB cap accepts
/// those replies while still bounding the allocation per message.
const KAD_MAX_PACKET_SIZE: usize = 1024 * 1024;

/// A single Bitswap frame may not exceed this size. Content is chunked into
/// 256 KiB `UnixFS` blocks, so this is only a sanity bound for hostile peers.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// The largest block this node will hand to a peer. Refusing bigger blocks is
/// deliberate: the node serves its own pinned data, not arbitrary bulk content.
const MAX_SERVED_BLOCK_BYTES: usize = 4 * 1024 * 1024;

/// Inbound Bitswap streams served concurrently, across all peers.
const MAX_INBOUND_SERVES: usize = 64;

/// Connected peers asked for a missing block. Bootstrap peers and peers that
/// recently delivered blocks come first; the DHT providers are asked in
/// addition. This keeps a block miss from fanning out to every peer we know.
const MAX_WANTED_PEERS: usize = 8;

/// Hard cap on established libp2p connections. Every connection is a file
/// descriptor; DHT lookups and provider announcements dial many peers, so
/// without a cap a busy node exhausts its fd limit (breaking iroh, logging
/// and Wasm plugin creation).
const MAX_ESTABLISHED_CONNECTIONS: u32 = 512;

/// Established connection count above which surplus connections are trimmed.
///
/// The hard cap alone leaves a DHT server that inbound peers fill refusing
/// both the runtime's own outbound queries and clients fetching its content.
/// Trimming back to [`CONNECTION_LOW_WATER`] keeps headroom for both instead of
/// sitting at [`MAX_ESTABLISHED_CONNECTIONS`].
const CONNECTION_HIGH_WATER: u32 = 448;

/// Established connection count trimming returns to.
const CONNECTION_LOW_WATER: u32 = 384;

/// A connection younger than this is never trimmed, so a client can complete
/// peer identification and send its first Bitswap want instead of losing the
/// connection to the inbound DHT flood.
const CONNECTION_GRACE: Duration = Duration::from_secs(10);

/// A peer with Bitswap traffic within this window is never trimmed.
const CONNECTION_ACTIVE_WINDOW: Duration = Duration::from_secs(30);

/// Cap on simultaneous connections to one peer.
const MAX_CONNECTIONS_PER_PEER: u32 = 4;

/// Cap on in-flight dials in each direction.
const MAX_PENDING_CONNECTIONS: u32 = 32;

/// Peers that recently delivered a block, remembered to ask them first.
const GOOD_PEERS: usize = 8;

/// How long a single peer gets to answer a Bitswap wantlist.
const BITSWAP_PEER_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a block fetch waits for DHT providers and their replies.
const FETCH_TIMEOUT: Duration = Duration::from_secs(45);

/// How long a block fetch waits for a first peer connection at startup.
const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// Replicate an IPNS record to at least three of the closest DHT peers.
const DHT_PUT_QUORUM: Quorum = Quorum::N(NonZeroUsize::new(3).expect("3 is non-zero"));

/// Failed attempts after which a DHT publication failure is warned about.
/// Retrying continues at [`DHT_PUBLISH_RETRY_MAX`] after the warning: the node
/// that needs it most is the one that started before its routing table was
/// populated.
const DHT_PUBLISH_WARN_ATTEMPTS: u32 = 4;

/// First retry delay for DHT record and provider publication; doubles after
/// each attempt up to [`DHT_PUBLISH_RETRY_MAX`].
const DHT_PUBLISH_RETRY_BASE: Duration = Duration::from_secs(5);

/// Cap on the retry delay. A pending publication is retried at this interval
/// until it succeeds; it is never dropped.
const DHT_PUBLISH_RETRY_MAX: Duration = Duration::from_secs(60);

/// Wait at most this long for the first DHT bootstrap before publishing anyway.
const DHT_READY_WAIT: Duration = Duration::from_secs(15);

/// The circuit relay v2 hop protocol a relay server advertises in identify.
const RELAY_HOP_PROTOCOL: StreamProtocol = StreamProtocol::new("/libp2p/circuit/relay/0.2.0/hop");

/// How long a relay candidate gets to accept a reservation request before the
/// next candidate is tried.
const RELAY_RESERVATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Delay before searching the DHT again after a failed reservation.
const RELAY_RETRY_DELAY: Duration = Duration::from_secs(15);

/// Interval between relay candidate searches while no reservation is held.
const RELAY_SEARCH_INTERVAL: Duration = Duration::from_secs(60);

/// DHT peers dialled per relay candidate search, so identify tells us whether
/// they serve circuit relay reservations.
const RELAY_CANDIDATE_DIALS: usize = 8;

/// Relay servers remembered as candidates.
const RELAY_CANDIDATES: usize = 64;

/// Configuration for the embedded libp2p peer.
#[derive(Clone, Debug)]
pub struct NetworkConfig {
    /// The 32-byte Ed25519 IPNS secret of the owning runtime. The libp2p
    /// `PeerId` derived from it is the runtime's `did:ma` IPNS name.
    pub secret: [u8; 32],
    /// Multiaddrs to connect to at startup and use for DHT bootstrapping.
    pub bootstrap: Vec<String>,
    /// TCP port to listen on for IPFS peers, `0` for dial-only.
    pub listen_port: u16,
    /// Answer inbound DHT queries and store third-party records.
    pub dht_server: bool,
    /// External multiaddrs announced to IPFS peers instead of the interface
    /// addresses, e.g. the dialable public address behind NAT. A node without
    /// one reserves a circuit relay slot instead.
    pub announce: Vec<String>,
}

/// A handle to the running libp2p swarm task.
#[derive(Clone)]
pub struct Network {
    commands: mpsc::UnboundedSender<Command>,
    control: Control,
    wants: Arc<Wants>,
    bootstrap_peers: Vec<PeerId>,
    local_peers: Arc<Mutex<Vec<PeerId>>>,
    good_peers: Arc<Mutex<Vec<PeerId>>>,
    local_peer_id: PeerId,
    /// Addresses the swarm reported as listening, shared with the swarm task.
    listen_addrs: Arc<Mutex<Vec<Multiaddr>>>,
    announce_addrs: Vec<Multiaddr>,
    dht_server: bool,
    /// When each peer last exchanged Bitswap traffic, shared with the swarm
    /// task's connection trimming.
    activity: Arc<Mutex<HashMap<PeerId, Instant>>>,
}

/// The IPFS peer's identity and dialable addresses, for the status endpoint.
///
/// `peer_id` is the libp2p `PeerId` in base58btc form — what an
/// `ipfs_bootstrap_peers` multiaddr needs after `/p2p/`. The `did:ma` name is
/// the same key in base36 IPNS form and is not accepted there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: String,
    pub listen_addrs: Vec<String>,
    pub announce_addrs: Vec<String>,
    pub dht_mode: &'static str,
}

impl Network {
    /// Start the libp2p swarm on the current Tokio runtime.
    pub fn spawn(config: &NetworkConfig, store: Arc<BlockStore>) -> Result<Self> {
        let SwarmParts {
            swarm,
            control,
            incoming,
            bootstrap_peers,
            announce,
        } = build_swarm(config)?;
        let local_peer_id = *swarm.local_peer_id();
        let wants = Arc::new(Wants::default());
        let local_peers = Arc::new(Mutex::new(Vec::new()));
        let good_peers = Arc::new(Mutex::new(Vec::new()));
        let listen_addrs = Arc::new(Mutex::new(Vec::new()));
        let activity = Arc::new(Mutex::new(HashMap::new()));
        let state = SwarmState {
            local_peers: Arc::clone(&local_peers),
            good_peers: Arc::clone(&good_peers),
            listen_addrs: Arc::clone(&listen_addrs),
            bootstrap_peers: bootstrap_peers.clone(),
            wants: Arc::clone(&wants),
            activity: Arc::clone(&activity),
            store: Some(Arc::clone(&store)),
            ..SwarmState::default()
        };
        let (commands, command_rx) = mpsc::unbounded_channel();
        tokio::spawn(run_swarm(
            swarm,
            command_rx,
            incoming,
            control.clone(),
            store,
            state,
        ));

        info!(
            %local_peer_id,
            dht = if config.dht_server { "server" } else { "client" },
            bootstrap = config.bootstrap.len(),
            listen_port = config.listen_port,
            announce = config.announce.len(),
            "{}",
            i18n::t("embedded-network-started")
        );

        Ok(Self {
            commands,
            control,
            wants,
            bootstrap_peers,
            local_peers,
            good_peers,
            local_peer_id,
            listen_addrs,
            announce_addrs: announce.iter().map(dialable_address).collect(),
            dht_server: config.dht_server,
            activity,
        })
    }

    /// This peer's libp2p identity and the addresses it can be dialled on.
    pub fn peer_info(&self) -> PeerInfo {
        let listen_addrs = self
            .listen_addrs
            .lock()
            .expect("listen-addrs lock poisoned")
            .iter()
            .map(ToString::to_string)
            .collect();
        PeerInfo {
            peer_id: self.local_peer_id.to_base58(),
            listen_addrs,
            announce_addrs: self
                .announce_addrs
                .iter()
                .map(ToString::to_string)
                .collect(),
            dht_mode: if self.dht_server { "server" } else { "client" },
        }
    }

    /// Fetch a block from IPFS peers. Blocks the calling thread, so it is only
    /// usable from inside a multi-threaded Tokio runtime.
    pub fn fetch_block_blocking(&self, cid: &Cid) -> Result<Vec<u8>> {
        super::block_on(self.fetch_block(cid))?
    }

    /// Look up every IPNS record for `name_bytes` in the DHT, up to `timeout`.
    /// The caller verifies the returned records.
    pub fn ipns_records_blocking(
        &self,
        name_bytes: &[u8],
        timeout: Duration,
    ) -> Result<Vec<Vec<u8>>> {
        super::block_on(self.ipns_records(name_bytes, timeout))?
    }

    /// Replicate an IPNS record to the DHT. Best effort: failures are logged
    /// by the swarm task and the local record remains authoritative.
    pub fn publish_ipns_blocking(&self, name_bytes: &[u8], record: &[u8]) {
        let command = Command::PutRecord {
            key: ipns_key(name_bytes),
            value: record.to_vec(),
        };
        if let Err(error) = self.send(command) {
            warn!(
                kind = "ipns",
                error = %format!("{error:#}"),
                "{}",
                i18n::t("embedded-dht-publish-failed")
            );
        }
    }

    /// Announce this node as a provider of `cid`. Best effort.
    pub fn provide_blocking(&self, cid: &Cid) {
        let command = Command::Provide {
            key: cid.hash().to_bytes(),
        };
        if let Err(error) = self.send(command) {
            warn!(
                %cid,
                kind = "provider",
                error = %format!("{error:#}"),
                "{}",
                i18n::t("embedded-dht-publish-failed")
            );
        }
    }

    async fn fetch_block(&self, cid: &Cid) -> Result<Vec<u8>> {
        if cid.hash().code() != MULTIHASH_SHA2_256 {
            bail!(
                "cannot fetch block {cid}: unsupported multihash code {:#x}, only sha2-256 is supported",
                cid.hash().code()
            );
        }
        let mut tried: HashSet<PeerId> = HashSet::new();
        let mut retried: HashSet<PeerId> = HashSet::new();
        let mut retry: Vec<PeerId> = Vec::new();
        let mut set = JoinSet::new();
        let connected = self.connected_peers().await;
        for peer in self.want_peers(connected) {
            tried.insert(peer);
            self.spawn_fetch(&mut set, peer, *cid);
        }

        let (sink, mut providers) = mpsc::unbounded_channel();
        self.send(Command::GetProviders {
            key: cid.hash().to_bytes(),
            sink,
        })?;

        let mut provider_count = 0usize;
        let mut providers_done = false;
        let deadline = tokio::time::sleep(FETCH_TIMEOUT);
        tokio::pin!(deadline);

        loop {
            if providers_done && set.is_empty() {
                if retry.is_empty() {
                    break;
                }
                for peer in std::mem::take(&mut retry) {
                    debug!(
                        %cid,
                        %peer,
                        retry = true,
                        "{}",
                        i18n::t("embedded-block-requesting")
                    );
                    self.spawn_fetch(&mut set, peer, *cid);
                }
                continue;
            }
            tokio::select! {
                () = &mut deadline => break,
                provider = providers.recv(), if !providers_done => match provider {
                    Some(peer) if tried.insert(peer) => {
                        provider_count += 1;
                        debug!(
                            %cid,
                            %peer,
                            "{}",
                            i18n::t("embedded-dht-provider-discovered")
                        );
                        self.spawn_fetch(&mut set, peer, *cid);
                    }
                    Some(_) => {}
                    None => providers_done = true,
                },
                joined = set.join_next(), if !set.is_empty() => match joined {
                    Some(Ok(Ok(bytes))) => {
                        set.abort_all();
                        return Ok(bytes);
                    }
                    Some(Ok(Err(error))) => {
                        record_peer_failure(cid, error, &mut retried, &mut retry);
                    }
                    Some(Err(error)) => {
                        debug!(
                            %cid,
                            error = %format!("{error:#}"),
                            "{}",
                            i18n::t("embedded-block-peer-failed")
                        );
                    }
                    None => {}
                },
            }
        }
        bail!(
            "block {cid} is not in the local block store and no IPFS peer could provide it \
             (asked {} peer(s), including {provider_count} DHT provider(s))",
            tried.len()
        )
    }

    /// The connected peers to ask for a missing block: bootstrap and local
    /// mDNS peers first, then peers that recently delivered blocks, then a few
    /// others.
    fn want_peers(&self, connected: Vec<PeerId>) -> Vec<PeerId> {
        let connected: HashSet<PeerId> = connected.into_iter().collect();
        let mut chosen: Vec<PeerId> = Vec::new();
        let local = self
            .local_peers
            .lock()
            .expect("local-peers lock poisoned")
            .clone();
        let good = self
            .good_peers
            .lock()
            .expect("good-peers lock poisoned")
            .clone();
        let preferred = local
            .into_iter()
            .chain(good)
            .chain(self.bootstrap_peers.iter().copied());
        for peer in preferred {
            if chosen.len() >= MAX_WANTED_PEERS {
                break;
            }
            if connected.contains(&peer) && !chosen.contains(&peer) {
                chosen.push(peer);
            }
        }
        for peer in &connected {
            if chosen.len() >= MAX_WANTED_PEERS {
                break;
            }
            if !chosen.contains(peer) {
                chosen.push(*peer);
            }
        }
        chosen
    }

    fn spawn_fetch(
        &self,
        set: &mut JoinSet<Result<Vec<u8>, PeerFetchError>>,
        peer: PeerId,
        cid: Cid,
    ) {
        let mut control = self.control.clone();
        let wants = Arc::clone(&self.wants);
        let good_peers = Arc::clone(&self.good_peers);
        let activity = Arc::clone(&self.activity);
        set.spawn(async move {
            mark_activity(&activity, peer);
            debug!(
                %peer,
                %cid,
                "{}",
                i18n::t("embedded-block-requesting")
            );
            let result = fetch_block_from_peer(&mut control, &wants, peer, cid).await;
            if result.is_ok() {
                remember_peer(&good_peers, peer);
            }
            result
        });
    }

    async fn ipns_records(&self, name_bytes: &[u8], timeout: Duration) -> Result<Vec<Vec<u8>>> {
        let (sink, mut records) = mpsc::unbounded_channel();
        self.send(Command::GetRecord {
            key: ipns_key(name_bytes),
            sink,
        })?;
        let mut found = Vec::new();
        let collect = async {
            while let Some(record) = records.recv().await {
                found.push(record);
            }
        };
        tokio::time::timeout(timeout, collect).await.map_err(|_| {
            anyhow!(
                "timed out after {}s looking up the IPNS record",
                timeout.as_secs()
            )
        })?;
        Ok(found)
    }

    async fn connected_peers(&self) -> Vec<PeerId> {
        let mut peers = self.connected_peers_once().await;
        if !peers.is_empty() {
            return peers;
        }
        let deadline = tokio::time::Instant::now() + CONNECT_WAIT;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            peers = self.connected_peers_once().await;
            if !peers.is_empty() {
                break;
            }
        }
        peers
    }

    async fn connected_peers_once(&self) -> Vec<PeerId> {
        let (reply, reply_rx) = oneshot::channel();
        if self.send(Command::ConnectedPeers(reply)).is_err() {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    fn send(&self, command: Command) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| anyhow!("the embedded IPFS network task has stopped"))
    }
}

fn remember_peer(good_peers: &Mutex<Vec<PeerId>>, peer: PeerId) {
    let mut peers = good_peers.lock().expect("good-peers lock poisoned");
    peers.retain(|known| *known != peer);
    peers.insert(0, peer);
    peers.truncate(GOOD_PEERS);
}

/// Record that a peer is exchanging Bitswap traffic now, so connection
/// trimming does not close it mid-transfer.
fn mark_activity(activity: &Mutex<HashMap<PeerId, Instant>>, peer: PeerId) {
    activity
        .lock()
        .expect("activity lock poisoned")
        .insert(peer, Instant::now());
}

/// The assembled swarm, its stream control, and the parsed addresses and peers
/// that configured it.
struct SwarmParts {
    swarm: Swarm<Behaviour>,
    control: Control,
    incoming: IncomingStreams,
    bootstrap_peers: Vec<PeerId>,
    announce: Vec<Multiaddr>,
}

/// Build the swarm, register Bitswap, and connect to the bootstrap peers.
fn build_swarm(config: &NetworkConfig) -> Result<SwarmParts> {
    let keypair = Keypair::ed25519_from_bytes(config.secret)
        .map_err(|_| anyhow!("invalid Ed25519 IPNS secret for the IPFS peer identity"))?;
    let bootstrap = parse_multiaddrs(&config.bootstrap, "ipfs_bootstrap_peers")?;
    let announce = parse_multiaddrs(&config.announce, "ipfs_announce_addrs")?;
    let dht_server = config.dht_server;

    let mut swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            libp2p::tcp::Config::default(),
            libp2p::noise::Config::new,
            libp2p::yamux::Config::default,
        )
        .context("building the IPFS TCP transport")?
        .with_dns()
        .context("initialising the DNS resolver for IPFS peers")?
        .with_relay_client(libp2p::noise::Config::new, libp2p::yamux::Config::default)
        .context("setting up the circuit relay client transport")?
        .with_behaviour(|key, relay| {
            let peer_id = key.public().to_peer_id();
            let mut kad_config = kad::Config::new(KAD_PROTOCOL);
            kad_config.set_query_timeout(Duration::from_secs(20));
            kad_config.set_max_packet_size(KAD_MAX_PACKET_SIZE);
            let mut kad =
                kad::Behaviour::with_config(peer_id, BoundedStore::new(peer_id), kad_config);
            let mode = if dht_server {
                kad::Mode::Server
            } else {
                kad::Mode::Client
            };
            kad.set_mode(Some(mode));
            let mdns = mdns::tokio::Behaviour::new(mdns::Config::default(), peer_id)?;
            let limits = libp2p::connection_limits::ConnectionLimits::default()
                .with_max_established(Some(MAX_ESTABLISHED_CONNECTIONS))
                .with_max_established_incoming(Some(CONNECTION_HIGH_WATER))
                .with_max_established_per_peer(Some(MAX_CONNECTIONS_PER_PEER))
                .with_max_pending_incoming(Some(MAX_PENDING_CONNECTIONS))
                .with_max_pending_outgoing(Some(MAX_PENDING_CONNECTIONS));
            Ok::<Behaviour, Box<dyn std::error::Error + Send + Sync>>(Behaviour {
                identify: identify::Behaviour::new(
                    identify::Config::new(IDENTIFY_PROTOCOL.to_string(), key.public())
                        .with_agent_version(format!("ma/{}", env!("CARGO_PKG_VERSION"))),
                ),
                kad,
                mdns,
                relay,
                dcutr: dcutr::Behaviour::new(peer_id),
                streams: libp2p_stream::Behaviour::new(),
                limits: libp2p::connection_limits::Behaviour::new(limits),
            })
        })
        .context("initialising the IPFS swarm behaviour")?
        .with_swarm_config(|config| {
            config
                .with_idle_connection_timeout(Duration::from_secs(120))
                .with_max_negotiating_inbound_streams(64)
        })
        .build();

    // Announced before any provider record is published, so a node behind NAT
    // announces the dialable address instead of a private one.
    for address in &announce {
        swarm.add_external_address(dialable_address(address));
    }

    let mut control = swarm.behaviour().streams.new_control();
    let incoming = control
        .accept(BITSWAP_PROTOCOL)
        .map_err(|_| anyhow!("the bitswap protocol is already registered"))?;

    let bootstrap_peers = add_bootstrap_peers(&mut swarm, &bootstrap);
    if let Err(error) = swarm.behaviour_mut().kad.bootstrap() {
        debug!(
            %error,
            "{}",
            i18n::t("embedded-dht-bootstrap-incomplete")
        );
    }

    if config.listen_port != 0 {
        let address: Multiaddr = format!("/ip4/0.0.0.0/tcp/{}", config.listen_port)
            .parse()
            .context("formatting the embedded IPFS listen address")?;
        swarm.listen_on(address).with_context(|| {
            format!(
                "listening for IPFS peers on tcp port {}",
                config.listen_port
            )
        })?;
    }

    Ok(SwarmParts {
        swarm,
        control,
        incoming,
        bootstrap_peers,
        announce,
    })
}

/// Register the bootstrap peers in the routing table and dial them, returning
/// the peer IDs.
fn add_bootstrap_peers(swarm: &mut Swarm<Behaviour>, bootstrap: &[Multiaddr]) -> Vec<PeerId> {
    let mut bootstrap_peers = Vec::new();
    for address in bootstrap {
        let peer = address.iter().find_map(|protocol| match protocol {
            Protocol::P2p(peer) => Some(peer),
            _ => None,
        });
        if let Some(peer) = peer {
            swarm
                .behaviour_mut()
                .kad
                .add_address(&peer, dialable_address(address));
            bootstrap_peers.push(peer);
        }
        let _ = swarm.dial(address.clone());
    }
    bootstrap_peers
}

/// The DHT key for an IPNS name: `/ipns/` + the binary peer ID.
fn ipns_key(name_bytes: &[u8]) -> Vec<u8> {
    let mut key = b"/ipns/".to_vec();
    key.extend_from_slice(name_bytes);
    key
}

fn dialable_address(address: &Multiaddr) -> Multiaddr {
    address
        .iter()
        .filter(|protocol| !matches!(protocol, Protocol::P2p(_)))
        .collect()
}

/// Parse multiaddr strings from a config key, naming the key in the error.
fn parse_multiaddrs(raw: &[String], key: &str) -> Result<Vec<Multiaddr>> {
    raw.iter()
        .map(|address| {
            address
                .parse::<Multiaddr>()
                .with_context(|| format!("invalid {key} entry {address:?}"))
        })
        .collect()
}

/// A loopback IP address, which is never preferred when another local
/// address is available.
fn is_loopback(address: &Multiaddr) -> bool {
    address.iter().any(|protocol| match protocol {
        Protocol::Ip4(ip) => ip.is_loopback(),
        Protocol::Ip6(ip) => ip.is_loopback(),
        _ => false,
    })
}

/// Whether `address` traverses a circuit relay.
fn is_relayed(address: &Multiaddr) -> bool {
    address
        .iter()
        .any(|protocol| matches!(protocol, Protocol::P2pCircuit))
}

/// Whether `ip` is routable from another network: private, loopback,
/// link-local, unspecified and carrier-grade NAT addresses only work on the
/// local network.
const fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            let octets = ip.octets();
            // 100.64.0.0/10 is carrier-grade NAT, which is no more dialable
            // than RFC 1918 space.
            let shared = octets[0] == 100 && (octets[1] & 0xc0) == 64;
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                || shared)
        }
        std::net::IpAddr::V6(ip) => {
            let segments = ip.segments();
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                // fc00::/7 unique local and fe80::/10 link-local addresses.
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// Whether a peer on another network can dial `address`.
///
/// A public IP, a DNS name or a `/p2p-circuit` relay address is dialable
/// anywhere; a private, loopback or link-local address is not. Announcing the
/// latter in a provider record hands out an address no remote peer can use.
fn is_dialable_external(address: &Multiaddr) -> bool {
    if is_relayed(address) {
        return true;
    }
    address.iter().any(|protocol| match protocol {
        Protocol::Ip4(ip) => is_public_ip(std::net::IpAddr::V4(ip)),
        Protocol::Ip6(ip) => is_public_ip(std::net::IpAddr::V6(ip)),
        Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Dnsaddr(_) => true,
        _ => false,
    })
}

/// A relay server's dialable TCP address from its identify info, or `None`
/// when the peer advertises only addresses we cannot dial.
fn relay_candidate_address(info: &identify::Info) -> Option<Multiaddr> {
    info.listen_addrs
        .iter()
        .filter(|address| !is_relayed(address))
        .filter(|address| address.iter().any(|p| matches!(p, Protocol::Tcp(_))))
        .filter(|address| is_dialable_external(address))
        .map(dialable_address)
        .next()
}

mod behaviour {
    // The derive expands `libp2p_stream`'s eventless handler call into
    // unreachable code; the generated `on_connection_handler_event` is never
    // reached for that behaviour, so silence the lint for this module.
    #![allow(unreachable_code)]

    use super::{dcutr, identify, kad, mdns, relay, BoundedStore, NetworkBehaviour};

    #[derive(NetworkBehaviour)]
    pub struct Behaviour {
        pub identify: identify::Behaviour,
        pub kad: kad::Behaviour<BoundedStore>,
        pub mdns: mdns::tokio::Behaviour,
        pub relay: relay::client::Behaviour,
        pub dcutr: dcutr::Behaviour,
        pub streams: libp2p_stream::Behaviour,
        pub limits: libp2p::connection_limits::Behaviour,
    }
}

/// A Kademlia record store with a bounded, evicting set of third-party entries.
///
/// `MemoryStore` refuses new records once it reaches its key limits, and
/// libp2p-kad logs every refused inbound provider record at `info`. On a DHT
/// server the public flood of third-party records fills both limits within
/// minutes, after which the runtime can no longer store its own IPNS or
/// provider records. This store evicts the oldest third-party record or
/// provider key to make room, never evicts the local peer's own entries, and
/// drops an overflowing inbound third-party record without failing the
/// request.
pub struct BoundedStore {
    inner: MemoryStore,
    local_peer: PeerId,
    record_keys: VecDeque<kad::RecordKey>,
    tracked_records: HashSet<kad::RecordKey>,
    provider_keys: VecDeque<kad::RecordKey>,
    tracked_providers: HashSet<kad::RecordKey>,
}

impl BoundedStore {
    /// Maximum stored value records and distinct provider keys.
    const MAX_KEYS: usize = 4096;

    fn new(local_peer: PeerId) -> Self {
        Self::with_max_keys(local_peer, Self::MAX_KEYS)
    }

    fn with_max_keys(local_peer: PeerId, max_keys: usize) -> Self {
        let config = kad::store::MemoryStoreConfig {
            max_records: max_keys,
            max_provided_keys: max_keys,
            ..kad::store::MemoryStoreConfig::default()
        };
        Self {
            inner: MemoryStore::with_config(local_peer, config),
            local_peer,
            record_keys: VecDeque::new(),
            tracked_records: HashSet::new(),
            provider_keys: VecDeque::new(),
            tracked_providers: HashSet::new(),
        }
    }

    fn track(
        queue: &mut VecDeque<kad::RecordKey>,
        set: &mut HashSet<kad::RecordKey>,
        key: kad::RecordKey,
    ) {
        if set.insert(key.clone()) {
            queue.push_back(key);
        }
    }

    /// Remove the oldest tracked third-party provider key, returning whether a
    /// slot was actually freed (a key holding only local providers is skipped).
    fn evict_provider_key(&mut self) -> bool {
        while let Some(key) = self.provider_keys.pop_front() {
            self.tracked_providers.remove(&key);
            let mut removed = false;
            for provider in self.inner.providers(&key) {
                if provider.provider != self.local_peer {
                    self.inner.remove_provider(&key, &provider.provider);
                    removed = true;
                }
            }
            if removed && self.inner.providers(&key).is_empty() {
                return true;
            }
        }
        false
    }

    /// Remove the oldest tracked third-party value record, skipping a key that
    /// now holds a local record.
    fn evict_record_key(&mut self) -> bool {
        while let Some(key) = self.record_keys.pop_front() {
            self.tracked_records.remove(&key);
            let Some(record) = self.inner.get(&key) else {
                continue;
            };
            if record.publisher == Some(self.local_peer) {
                continue;
            }
            self.inner.remove(&key);
            return true;
        }
        false
    }
}

impl RecordStore for BoundedStore {
    type RecordsIter<'a>
        = <MemoryStore as RecordStore>::RecordsIter<'a>
    where
        Self: 'a;
    type ProvidedIter<'a>
        = <MemoryStore as RecordStore>::ProvidedIter<'a>
    where
        Self: 'a;

    fn get(&self, key: &kad::RecordKey) -> Option<std::borrow::Cow<'_, Record>> {
        self.inner.get(key)
    }

    fn put(&mut self, record: Record) -> kad::store::Result<()> {
        let key = record.key.clone();
        let local = record.publisher == Some(self.local_peer);
        match self.inner.put(record.clone()) {
            Ok(()) => {
                if local {
                    self.tracked_records.remove(&key);
                } else {
                    Self::track(&mut self.record_keys, &mut self.tracked_records, key);
                }
                Ok(())
            }
            Err(kad::store::Error::MaxRecords) if local => {
                while self.evict_record_key() {
                    if self.inner.put(record.clone()).is_ok() {
                        self.tracked_records.remove(&key);
                        return Ok(());
                    }
                }
                self.inner.put(record)
            }
            Err(kad::store::Error::MaxRecords) => {
                if self.evict_record_key() {
                    let _ = self.inner.put(record);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn remove(&mut self, key: &kad::RecordKey) {
        self.inner.remove(key);
        self.tracked_records.remove(key);
    }

    fn records(&self) -> Self::RecordsIter<'_> {
        self.inner.records()
    }

    fn add_provider(&mut self, record: kad::ProviderRecord) -> kad::store::Result<()> {
        let key = record.key.clone();
        let local = record.provider == self.local_peer;
        match self.inner.add_provider(record.clone()) {
            Ok(()) => {
                if local {
                    self.tracked_providers.remove(&key);
                } else {
                    Self::track(&mut self.provider_keys, &mut self.tracked_providers, key);
                }
                Ok(())
            }
            Err(kad::store::Error::MaxProvidedKeys) if local => {
                while self.evict_provider_key() {
                    if self.inner.add_provider(record.clone()).is_ok() {
                        self.tracked_providers.remove(&key);
                        return Ok(());
                    }
                }
                self.inner.add_provider(record)
            }
            Err(kad::store::Error::MaxProvidedKeys) => {
                if self.evict_provider_key() {
                    let _ = self.inner.add_provider(record);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn providers(&self, key: &kad::RecordKey) -> Vec<kad::ProviderRecord> {
        self.inner.providers(key)
    }

    fn provided(&self) -> Self::ProvidedIter<'_> {
        self.inner.provided()
    }

    fn remove_provider(&mut self, key: &kad::RecordKey, provider: &PeerId) {
        self.inner.remove_provider(key, provider);
        if self.inner.providers(key).is_empty() {
            self.tracked_providers.remove(key);
        }
    }
}

use behaviour::{Behaviour, BehaviourEvent};

enum Command {
    ConnectedPeers(oneshot::Sender<Vec<PeerId>>),
    GetProviders {
        key: Vec<u8>,
        sink: mpsc::UnboundedSender<PeerId>,
    },
    GetRecord {
        key: Vec<u8>,
        sink: mpsc::UnboundedSender<Vec<u8>>,
    },
    PutRecord {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Provide {
        key: Vec<u8>,
    },
}

/// A DHT record publication waiting to be replicated (or retried).
struct PendingPut {
    value: Vec<u8>,
    attempts: u32,
    /// When the next retry is due; `None` while a query is in flight.
    due: Option<tokio::time::Instant>,
}

/// A provider announcement waiting to be (re-)published.
struct PendingProvide {
    attempts: u32,
    /// When the next retry is due; `None` while a query is in flight.
    due: Option<tokio::time::Instant>,
}

/// Exponential backoff between DHT publication attempts: 5s, 10s, 20s, 40s,
/// then every 60s.
fn put_retry_delay(attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(4);
    (DHT_PUBLISH_RETRY_BASE * 2u32.saturating_pow(exponent)).min(DHT_PUBLISH_RETRY_MAX)
}

/// Connected peers and routing-table entries, for publication diagnostics.
///
/// Both zero means the node has no DHT at all: either the bootstrap peers are
/// unreachable or the host cannot reach the network.
fn peer_counts(swarm: &mut Swarm<Behaviour>) -> (usize, usize) {
    let peers = swarm.connected_peers().count();
    let routing = swarm
        .behaviour_mut()
        .kad
        .kbuckets()
        .map(|bucket| bucket.num_entries())
        .sum();
    (peers, routing)
}

/// Established connections per peer, tracked so surplus connections can be
/// trimmed before the swarm hits [`MAX_ESTABLISHED_CONNECTIONS`].
#[derive(Default)]
struct Connections {
    peers: HashMap<PeerId, PeerConnection>,
}

struct PeerConnection {
    /// Established connections to this peer.
    count: u32,
    /// When the first of the current connections was established.
    since: Instant,
}

impl Connections {
    fn established(&mut self, peer: PeerId, num_established: u32, now: Instant) {
        let connection = self.peers.entry(peer).or_insert(PeerConnection {
            count: 0,
            since: now,
        });
        connection.count = num_established;
    }

    fn closed(&mut self, peer: PeerId, remaining: u32) {
        if remaining == 0 {
            self.peers.remove(&peer);
        } else if let Some(connection) = self.peers.get_mut(&peer) {
            connection.count = remaining;
        }
    }

    fn total(&self) -> u32 {
        self.peers.values().fold(0u32, |total, connection| {
            total.saturating_add(connection.count)
        })
    }

    /// Peers that may be disconnected, oldest first, with their connection
    /// counts. Peers for which `keep` returns true, and connections younger
    /// than `grace`, are never offered.
    fn prune_candidates(
        &self,
        keep: impl Fn(&PeerId) -> bool,
        now: Instant,
        grace: Duration,
    ) -> Vec<(PeerId, u32)> {
        let mut candidates: Vec<(PeerId, u32, Instant)> = self
            .peers
            .iter()
            .filter(|(peer, connection)| {
                !keep(peer) && now.saturating_duration_since(connection.since) >= grace
            })
            .map(|(peer, connection)| (*peer, connection.count, connection.since))
            .collect();
        candidates.sort_by_key(|(_, _, since)| *since);
        candidates
            .into_iter()
            .map(|(peer, count, _)| (peer, count))
            .collect()
    }
}

/// Automatic circuit relay reservation for a node with no dialable address.
///
/// A node behind NAT has no address a peer can dial, so provider records
/// carry nothing a remote peer or a pinning service can reach. Kubo's
/// auto-relay solves this by finding relay servers through the DHT, reserving
/// a slot on one and announcing the resulting `/p2p-circuit` address; this is
/// the same loop, driven by the peers identify tells us serve relay
/// reservations.
#[derive(Default)]
struct RelayState {
    /// Relay servers that advertised the hop protocol, in discovery order.
    candidates: Vec<RelayCandidate>,
    /// Candidates that refused a reservation or never answered.
    rejected: HashSet<PeerId>,
    /// The reservation being requested or held.
    reservation: Option<RelayReservation>,
    /// When the next candidate search may start.
    next_search: Option<tokio::time::Instant>,
    /// The closest-peer lookup currently in flight.
    search: Option<kad::QueryId>,
}

struct RelayCandidate {
    peer: PeerId,
    address: Multiaddr,
}

struct RelayReservation {
    listener: ListenerId,
    relay: PeerId,
    confirmed: bool,
    since: Instant,
}

impl RelayState {
    /// The first candidate not tried yet, in discovery order.
    fn next_candidate(&self) -> Option<(PeerId, Multiaddr)> {
        self.candidates
            .iter()
            .find(|candidate| !self.rejected.contains(&candidate.peer))
            .map(|candidate| (candidate.peer, candidate.address.clone()))
    }
}

/// Mutable state of the swarm task: outstanding DHT queries and publications.
#[derive(Default)]
struct SwarmState {
    record_queries: HashMap<kad::QueryId, mpsc::UnboundedSender<Vec<u8>>>,
    provider_queries: HashMap<kad::QueryId, mpsc::UnboundedSender<PeerId>>,
    pending_puts: HashMap<Vec<u8>, PendingPut>,
    pending_provides: HashMap<Vec<u8>, PendingProvide>,
    deferred: Vec<Command>,
    local_peers: Arc<Mutex<Vec<PeerId>>>,
    good_peers: Arc<Mutex<Vec<PeerId>>>,
    listen_addrs: Arc<Mutex<Vec<Multiaddr>>>,
    bootstrap_peers: Vec<PeerId>,
    wants: Arc<Wants>,
    activity: Arc<Mutex<HashMap<PeerId, Instant>>>,
    connections: Connections,
    dht_ready: bool,
    /// The local store, read to re-announce pinned roots once the node has a
    /// dialable address to put in its provider records.
    store: Option<Arc<BlockStore>>,
    /// Dialable external addresses the pinned roots were last announced for.
    /// A relayed address is replaced when the reservation moves to another
    /// relay, which warrants a fresh announcement.
    announced_roots: Vec<Multiaddr>,
    /// Circuit relay reservation state.
    relay: RelayState,
}

impl SwarmState {
    /// Close the oldest surplus connections once the swarm approaches its hard
    /// connection cap.
    ///
    /// The hard cap alone lets a DHT server filled by inbound peers refuse both
    /// the runtime's own outbound queries and clients fetching its content.
    /// Trimming to [`CONNECTION_LOW_WATER`] leaves headroom for both; bootstrap
    /// peers, mDNS peers, known-good peers, peers with a pending want, any
    /// peer with recent Bitswap activity and connections younger than
    /// [`CONNECTION_GRACE`] are never trimmed.
    fn trim_connections(&self, swarm: &mut Swarm<Behaviour>) {
        let total = self.connections.total();
        if total < CONNECTION_HIGH_WATER {
            return;
        }
        let now = Instant::now();
        let keep: HashSet<PeerId> = self
            .bootstrap_peers
            .iter()
            .copied()
            .chain(
                self.local_peers
                    .lock()
                    .expect("local-peers lock poisoned")
                    .iter()
                    .copied(),
            )
            .chain(
                self.good_peers
                    .lock()
                    .expect("good-peers lock poisoned")
                    .iter()
                    .copied(),
            )
            .collect();
        let active: HashSet<PeerId> = self
            .activity
            .lock()
            .expect("activity lock poisoned")
            .iter()
            .filter(|(_, seen)| now.saturating_duration_since(**seen) < CONNECTION_ACTIVE_WINDOW)
            .map(|(peer, _)| *peer)
            .collect();
        let wants = Arc::clone(&self.wants);
        let candidates = self.connections.prune_candidates(
            |peer| keep.contains(peer) || active.contains(peer) || wants.has_waiter(*peer),
            now,
            CONNECTION_GRACE,
        );
        let mut excess = total - CONNECTION_LOW_WATER;
        for (peer, connections) in candidates {
            if excess == 0 {
                break;
            }
            if swarm.disconnect_peer_id(peer).is_ok() {
                excess = excess.saturating_sub(connections);
            }
        }
    }

    /// Start publishing once the routing table is populated. Until then
    /// publications wait in `deferred`, because a record put sent while the
    /// bootstrap query is still running cannot reach a quorum.
    fn mark_dht_ready(&mut self, swarm: &mut Swarm<Behaviour>) {
        if self.dht_ready {
            return;
        }
        self.dht_ready = true;
        for command in std::mem::take(&mut self.deferred) {
            self.on_command(command, swarm);
        }
        // A node without a dialable address of its own needs a relay before its
        // provider records can carry anything a remote peer can reach.
        self.search_relay(swarm);
    }

    fn on_command(&mut self, command: Command, swarm: &mut Swarm<Behaviour>) {
        match command {
            Command::ConnectedPeers(reply) => {
                let _ = reply.send(swarm.connected_peers().copied().collect());
            }
            Command::GetProviders { key, sink } => {
                let query = swarm
                    .behaviour_mut()
                    .kad
                    .get_providers(kad::RecordKey::from(key));
                self.provider_queries.insert(query, sink);
            }
            Command::GetRecord { key, sink } => {
                let query = swarm
                    .behaviour_mut()
                    .kad
                    .get_record(kad::RecordKey::from(key));
                self.record_queries.insert(query, sink);
            }
            Command::PutRecord { key, value } => {
                if !self.dht_ready {
                    debug!(
                        kind = "record",
                        "{}",
                        i18n::t("embedded-dht-publish-deferred")
                    );
                    self.deferred.push(Command::PutRecord { key, value });
                    return;
                }
                self.pending_puts.insert(
                    key.clone(),
                    PendingPut {
                        value: value.clone(),
                        attempts: 1,
                        due: None,
                    },
                );
                if !Self::issue_put(swarm, &key, value) {
                    self.pending_puts.remove(&key);
                }
            }
            Command::Provide { key } => {
                if !self.dht_ready {
                    debug!(
                        kind = "provider",
                        "{}",
                        i18n::t("embedded-dht-publish-deferred")
                    );
                    self.deferred.push(Command::Provide { key });
                    return;
                }
                self.pending_provides.insert(
                    key.clone(),
                    PendingProvide {
                        attempts: 1,
                        due: None,
                    },
                );
                if !Self::issue_provide(swarm, &key) {
                    self.pending_provides.remove(&key);
                }
            }
        }
    }

    fn issue_put(swarm: &mut Swarm<Behaviour>, key: &[u8], value: Vec<u8>) -> bool {
        let record = Record::new(kad::RecordKey::from(key.to_vec()), value);
        if let Err(error) = swarm.behaviour_mut().kad.put_record(record, DHT_PUT_QUORUM) {
            warn!(
                kind = "record",
                %error,
                "{}",
                i18n::t("embedded-dht-publish-failed")
            );
            return false;
        }
        true
    }

    fn issue_provide(swarm: &mut Swarm<Behaviour>, key: &[u8]) -> bool {
        debug!(
            key = %hex::encode(key),
            "{}",
            i18n::t("embedded-dht-provider-announcing")
        );
        if let Err(error) = swarm
            .behaviour_mut()
            .kad
            .start_providing(kad::RecordKey::from(key.to_vec()))
        {
            warn!(
                kind = "provider",
                %error,
                "{}",
                i18n::t("embedded-dht-publish-failed")
            );
            return false;
        }
        true
    }

    /// Re-issue the record puts and provider announcements whose retry
    /// backoff has elapsed. Entries with an in-flight query are skipped:
    /// only a completed failure schedules a retry.
    fn retry_due(&mut self, swarm: &mut Swarm<Behaviour>) {
        let now = tokio::time::Instant::now();
        let due_puts: Vec<(Vec<u8>, Vec<u8>)> = self
            .pending_puts
            .iter()
            .filter(|(_, pending)| pending.due.is_some_and(|due| due <= now))
            .map(|(key, pending)| (key.clone(), pending.value.clone()))
            .collect();
        for (key, value) in due_puts {
            let attempts = match self.pending_puts.get_mut(&key) {
                Some(pending) => {
                    pending.attempts += 1;
                    pending.due = None;
                    pending.attempts
                }
                None => 1,
            };
            debug!(
                kind = "record",
                attempts,
                "{}",
                i18n::t("embedded-dht-retrying")
            );
            if !Self::issue_put(swarm, &key, value) {
                self.pending_puts.remove(&key);
            }
        }
        let due_provides: Vec<Vec<u8>> = self
            .pending_provides
            .iter()
            .filter(|(_, pending)| pending.due.is_some_and(|due| due <= now))
            .map(|(key, _)| key.clone())
            .collect();
        for key in due_provides {
            let attempts = match self.pending_provides.get_mut(&key) {
                Some(pending) => {
                    pending.attempts += 1;
                    pending.due = None;
                    pending.attempts
                }
                None => 1,
            };
            debug!(
                kind = "provider",
                attempts,
                "{}",
                i18n::t("embedded-dht-retrying")
            );
            if !Self::issue_provide(swarm, &key) {
                self.pending_provides.remove(&key);
            }
        }
    }

    /// Re-announce every pinned root now that the node has a dialable address
    /// for its provider records.
    ///
    /// Provider announcements issued before a dialable address is known carry
    /// none: peers record the provider but cannot dial it. Announcing again
    /// once a public or relayed external address is confirmed replaces those
    /// records with ones that carry the address. Each dialable address triggers
    /// one announcement; a relayed address that expired and returned is a new
    /// address.
    fn announce_pinned_roots(&mut self, swarm: &mut Swarm<Behaviour>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let mut fresh: Vec<Multiaddr> = Vec::new();
        for address in swarm.external_addresses() {
            if is_dialable_external(address) && !self.announced_roots.contains(address) {
                fresh.push(address.clone());
            }
        }
        if fresh.is_empty() {
            return;
        }
        self.announced_roots.extend(fresh);
        for root in store.pinned_roots() {
            let Ok(cid) = root.parse::<Cid>() else {
                continue;
            };
            self.on_command(
                Command::Provide {
                    key: cid.hash().to_bytes(),
                },
                swarm,
            );
        }
    }

    /// Whether `swarm` has an address a peer on another network can dial.
    /// Without one the node needs a circuit relay reservation.
    fn has_dialable_address(swarm: &Swarm<Behaviour>) -> bool {
        swarm.external_addresses().any(is_dialable_external)
    }

    /// Ask a relay server for a reservation, if the node needs one and has an
    /// untried candidate.
    fn reserve_relay(&mut self, swarm: &mut Swarm<Behaviour>) {
        if self.relay.reservation.is_some() || Self::has_dialable_address(swarm) {
            return;
        }
        let Some((relay, address)) = self.relay.next_candidate() else {
            return;
        };
        let listen = address
            .clone()
            .with(Protocol::P2p(relay))
            .with(Protocol::P2pCircuit);
        match swarm.listen_on(listen) {
            Ok(listener) => {
                debug!(
                    %relay,
                    %address,
                    "{}",
                    i18n::t("embedded-relay-reserving")
                );
                self.relay.reservation = Some(RelayReservation {
                    listener,
                    relay,
                    confirmed: false,
                    since: Instant::now(),
                });
            }
            Err(error) => {
                warn!(
                    %relay,
                    %address,
                    error = %format!("{error:#}"),
                    "{}",
                    i18n::t("embedded-listener-error")
                );
                self.relay.rejected.insert(relay);
            }
        }
    }

    /// Look for a relay server through the DHT, unless the node is already
    /// dialable or has a reservation in hand.
    fn search_relay(&mut self, swarm: &mut Swarm<Behaviour>) {
        if self.relay.reservation.is_some() || Self::has_dialable_address(swarm) {
            return;
        }
        self.reserve_relay(swarm);
        if self.relay.reservation.is_some() || self.relay.search.is_some() {
            return;
        }
        let now = tokio::time::Instant::now();
        if self.relay.next_search.is_some_and(|next| now < next) {
            return;
        }
        self.relay.next_search = Some(now + RELAY_SEARCH_INTERVAL);
        let local_peer_id = *swarm.local_peer_id();
        let query = swarm.behaviour_mut().kad.get_closest_peers(local_peer_id);
        self.relay.search = Some(query);
    }

    /// Remember a relay server that identify told us serves relay reservations,
    /// and reserve a slot on it if the node needs one.
    fn on_identify(&mut self, peer: PeerId, info: &identify::Info, swarm: &mut Swarm<Behaviour>) {
        if !info.protocols.contains(&RELAY_HOP_PROTOCOL) {
            return;
        }
        let Some(address) = relay_candidate_address(info) else {
            return;
        };
        self.relay
            .candidates
            .retain(|candidate| candidate.peer != peer);
        if !self.relay.rejected.contains(&peer) {
            self.relay.candidates.push(RelayCandidate { peer, address });
            self.relay.candidates.truncate(RELAY_CANDIDATES);
        }
        self.reserve_relay(swarm);
    }

    fn on_relay_event(&mut self, event: &relay::client::Event, swarm: &mut Swarm<Behaviour>) {
        if let relay::client::Event::ReservationReqAccepted {
            relay_peer_id,
            renewal,
            limit,
        } = event
        {
            if let Some(reservation) = self.relay.reservation.as_mut() {
                reservation.confirmed = true;
            }
            if !renewal {
                info!(
                    relay = %relay_peer_id,
                    limit = ?limit,
                    "{}",
                    i18n::t("embedded-relay-reserved")
                );
            }
            self.announce_pinned_roots(swarm);
        }
    }

    /// A relayed listener closed: the reservation is gone, so try another
    /// relay and give the pinned roots the new address to announce.
    fn on_listener_closed(
        &mut self,
        listener_id: ListenerId,
        reason: Result<(), std::io::Error>,
        swarm: &mut Swarm<Behaviour>,
    ) {
        let Some(reservation) = self.relay.reservation.as_ref() else {
            return;
        };
        if reservation.listener != listener_id {
            return;
        }
        let reservation = self.relay.reservation.take().expect("checked above");
        // A relay that answered before is worth asking again; one that refused
        // the first request is not.
        if reservation.confirmed {
            debug!(
                relay = %reservation.relay,
                "{}",
                i18n::t("embedded-relay-reserving")
            );
        } else {
            self.relay.rejected.insert(reservation.relay);
            if let Err(error) = reason {
                warn!(
                    relay = %reservation.relay,
                    %error,
                    "{}",
                    i18n::t("embedded-listener-error")
                );
            }
        }
        self.relay.next_search = Some(tokio::time::Instant::now() + RELAY_RETRY_DELAY);
        self.announced_roots.retain(|address| !is_relayed(address));
        self.search_relay(swarm);
    }

    /// Retry a reservation that the relay never answered, and look for a relay
    /// while none is held.
    fn relay_tick(&mut self, swarm: &mut Swarm<Behaviour>) {
        if let Some(reservation) = self.relay.reservation.as_ref() {
            if !reservation.confirmed && reservation.since.elapsed() >= RELAY_RESERVATION_TIMEOUT {
                let reservation = self.relay.reservation.take().expect("checked above");
                debug!(
                    relay = %reservation.relay,
                    "{}",
                    i18n::t("embedded-relay-reserving")
                );
                self.relay.rejected.insert(reservation.relay);
                let _ = swarm.remove_listener(reservation.listener);
                self.relay.next_search = None;
                self.search_relay(swarm);
            }
            return;
        }
        self.search_relay(swarm);
    }

    /// Record a listen address for the status endpoint, without duplicates.
    fn remember_listen_addr(&self, address: &Multiaddr) {
        let mut listen = self
            .listen_addrs
            .lock()
            .expect("listen-addrs lock poisoned");
        if !listen.contains(address) {
            listen.push(address.clone());
        }
    }

    fn on_event(&mut self, event: SwarmEvent<BehaviourEvent>, swarm: &mut Swarm<Behaviour>) {
        match event {
            SwarmEvent::NewListenAddr { address, .. } => {
                self.remember_listen_addr(&address);
                // A relayed listen address omits the relay's peer id; the relay
                // client behaviour confirms the dialable form itself, with the
                // peer id in it.
                if !is_relayed(&address) && is_dialable_external(&address) {
                    // Announce a public listen address as an external address so
                    // other IPFS peers can dial us back over the DHT.
                    swarm.add_external_address(address);
                    self.announce_pinned_roots(swarm);
                }
            }
            SwarmEvent::ListenerError { error, .. } => {
                warn!(error = %format!("{error:#}"), "{}", i18n::t("embedded-listener-error"));
            }
            SwarmEvent::ListenerClosed {
                listener_id,
                reason,
                ..
            } => self.on_listener_closed(listener_id, reason, swarm),
            SwarmEvent::ExternalAddrConfirmed { address } => {
                if is_dialable_external(&address) {
                    self.announce_pinned_roots(swarm);
                }
            }
            SwarmEvent::ExternalAddrExpired { address } => {
                self.announced_roots.retain(|known| *known != address);
            }
            SwarmEvent::ConnectionEstablished {
                peer_id,
                endpoint,
                num_established,
                ..
            } => {
                self.connections
                    .established(peer_id, num_established.get(), Instant::now());
                if let ConnectedPoint::Dialer { address, .. } = &endpoint {
                    swarm
                        .behaviour_mut()
                        .kad
                        .add_address(&peer_id, dialable_address(address));
                }
                self.trim_connections(swarm);
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                num_established,
                ..
            } => {
                self.connections.closed(peer_id, num_established);
            }
            SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Discovered(peers))) => {
                self.on_mdns_discovered(peers, swarm);
            }
            SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                id,
                result,
                step,
                ..
            })) => self.on_kad_event(id, result, step.last, swarm),
            SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received {
                peer_id,
                info,
                ..
            })) => self.on_identify(peer_id, &info, swarm),
            SwarmEvent::Behaviour(BehaviourEvent::Relay(event)) => {
                self.on_relay_event(&event, swarm);
            }
            SwarmEvent::Behaviour(BehaviourEvent::Dcutr(dcutr::Event {
                remote_peer_id,
                result,
            })) => Self::log_dcutr(remote_peer_id, &result),
            _ => {}
        }
    }

    /// Dial peers discovered on the local network and add them to the routing
    /// table.
    fn on_mdns_discovered(&self, peers: Vec<(PeerId, Multiaddr)>, swarm: &mut Swarm<Behaviour>) {
        let local_id = *swarm.local_peer_id();
        let mut discovered: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
        for (peer_id, address) in peers {
            if peer_id != local_id {
                discovered
                    .entry(peer_id)
                    .or_default()
                    .push(dialable_address(&address));
            }
        }
        for (peer_id, addresses) in discovered {
            let tcp: Vec<Multiaddr> = addresses
                .iter()
                .filter(|address| address.iter().any(|p| matches!(p, Protocol::Tcp(_))))
                .cloned()
                .collect();
            let Some(dial) = tcp
                .iter()
                .find(|address| !is_loopback(address))
                .or_else(|| tcp.first())
                .cloned()
            else {
                continue;
            };
            debug!(
                %peer_id,
                %dial,
                "{}",
                i18n::t("embedded-mdns-discovered")
            );
            remember_peer(&self.local_peers, peer_id);
            for address in &tcp {
                swarm
                    .behaviour_mut()
                    .kad
                    .add_address(&peer_id, address.clone());
            }
            if swarm
                .connected_peers()
                .any(|connected| *connected == peer_id)
            {
                continue;
            }
            let _ = swarm.dial(
                DialOpts::peer_id(peer_id)
                    .addresses(vec![dial])
                    .condition(PeerCondition::DisconnectedAndNotDialing)
                    .build(),
            );
        }
    }

    /// A hole-punch attempt ended; a success means the relayed connection has
    /// been upgraded to a direct one.
    fn log_dcutr(
        remote_peer_id: PeerId,
        result: &Result<libp2p::swarm::ConnectionId, dcutr::Error>,
    ) {
        if result.is_ok() {
            debug!(
                peer = %remote_peer_id,
                "{}",
                i18n::t("embedded-direct-connection")
            );
        }
    }

    fn on_kad_event(
        &mut self,
        id: kad::QueryId,
        result: kad::QueryResult,
        last_step: bool,
        swarm: &mut Swarm<Behaviour>,
    ) {
        match result {
            kad::QueryResult::GetRecord(Ok(kad::GetRecordOk::FoundRecord(record))) => {
                if let Some(sink) = self.record_queries.get(&id) {
                    let _ = sink.send(record.record.value);
                }
            }
            kad::QueryResult::GetRecord(Ok(kad::GetRecordOk::FinishedWithNoAdditionalRecord {
                ..
            })) => {
                self.record_queries.remove(&id);
            }
            kad::QueryResult::GetRecord(Err(_error)) => {
                self.record_queries.remove(&id);
            }
            kad::QueryResult::GetProviders(Ok(kad::GetProvidersOk::FoundProviders {
                providers,
                ..
            })) => {
                if let Some(sink) = self.provider_queries.get(&id) {
                    for peer in providers {
                        // Dial while the query is still alive, because kad keeps
                        // provider-record addresses on the query and drops them
                        // when it finishes.
                        if !swarm.connected_peers().any(|connected| *connected == peer) {
                            let _ = swarm.dial(
                                DialOpts::peer_id(peer)
                                    .condition(PeerCondition::Disconnected)
                                    .build(),
                            );
                        }
                        let _ = sink.send(peer);
                    }
                }
            }
            kad::QueryResult::GetProviders(Ok(
                kad::GetProvidersOk::FinishedWithNoAdditionalRecord { .. },
            )) => {
                self.provider_queries.remove(&id);
            }
            kad::QueryResult::GetProviders(Err(_error)) => {
                self.provider_queries.remove(&id);
            }
            kad::QueryResult::PutRecord(Ok(outcome)) => {
                let attempts = self
                    .pending_puts
                    .remove(&outcome.key.to_vec())
                    .map_or(1, |pending| pending.attempts);
                Self::log_publish_complete("record", outcome.key.to_vec(), attempts, swarm);
            }
            kad::QueryResult::PutRecord(Err(error)) => {
                let (peers, routing) = peer_counts(swarm);
                self.on_put_error(&error, peers, routing);
            }
            kad::QueryResult::StartProviding(Ok(outcome)) => {
                let attempts = self
                    .pending_provides
                    .remove(&outcome.key.to_vec())
                    .map_or(1, |pending| pending.attempts);
                Self::log_publish_complete("provider", outcome.key.to_vec(), attempts, swarm);
            }
            kad::QueryResult::StartProviding(Err(error)) => {
                let (peers, routing) = peer_counts(swarm);
                self.on_provide_error(&error, peers, routing);
            }
            kad::QueryResult::RepublishRecord(Err(error)) => {
                warn!(
                    kind = "record",
                    %error,
                    "{}",
                    i18n::t("embedded-dht-publish-failed")
                );
            }
            kad::QueryResult::RepublishProvider(Err(error)) => {
                warn!(
                    kind = "provider",
                    %error,
                    "{}",
                    i18n::t("embedded-dht-publish-failed")
                );
            }
            kad::QueryResult::Bootstrap(Ok(_)) => {
                if last_step {
                    self.mark_dht_ready(swarm);
                }
            }
            kad::QueryResult::Bootstrap(Err(error)) => {
                debug!(
                    %error,
                    "{}",
                    i18n::t("embedded-dht-bootstrap-incomplete")
                );
            }
            kad::QueryResult::GetClosestPeers(Ok(outcome)) => {
                self.finish_relay_search(id);
                self.dial_relay_candidates(&outcome.peers, swarm);
                self.reserve_relay(swarm);
            }
            kad::QueryResult::GetClosestPeers(Err(_error)) => self.finish_relay_search(id),
            _ => {}
        }
    }

    /// Clear the relay candidate lookup once its result arrived.
    fn finish_relay_search(&mut self, id: kad::QueryId) {
        if self.relay.search == Some(id) {
            self.relay.search = None;
        }
    }

    /// The closest peers are ordinary DHT nodes: dial a few of them so identify
    /// tells us which of them serve relay reservations.
    fn dial_relay_candidates(&self, peers: &[kad::PeerInfo], swarm: &mut Swarm<Behaviour>) {
        for peer in peers
            .iter()
            .filter(|peer| !self.relay.rejected.contains(&peer.peer_id))
            .filter(|peer| !peer.addrs.is_empty())
            .take(RELAY_CANDIDATE_DIALS)
        {
            if swarm
                .connected_peers()
                .any(|connected| *connected == peer.peer_id)
            {
                continue;
            }
            let _ = swarm.dial(
                DialOpts::peer_id(peer.peer_id)
                    .addresses(peer.addrs.clone())
                    .condition(PeerCondition::Disconnected)
                    .build(),
            );
        }
    }

    /// Log a completed publication. A publication that needed retries is worth
    /// an info line: it is the only evidence that a slow DHT caught up.
    fn log_publish_complete(kind: &str, key: Vec<u8>, attempts: u32, swarm: &mut Swarm<Behaviour>) {
        let key = hex::encode(key);
        if attempts <= 1 {
            debug!(
                kind,
                key,
                attempts,
                "{}",
                i18n::t("embedded-dht-publish-complete")
            );
            return;
        }
        let (peers, routing) = peer_counts(swarm);
        info!(
            kind,
            key,
            attempts,
            peers,
            routing,
            "{}",
            i18n::t("embedded-dht-publish-complete")
        );
    }

    fn on_provide_error(&mut self, error: &kad::AddProviderError, peers: usize, routing: usize) {
        let key = error.key().to_vec();
        let attempts = match self.pending_provides.get_mut(&key) {
            Some(pending) => {
                pending.due = Some(tokio::time::Instant::now() + put_retry_delay(pending.attempts));
                pending.attempts
            }
            None => DHT_PUBLISH_WARN_ATTEMPTS,
        };
        if attempts >= DHT_PUBLISH_WARN_ATTEMPTS {
            warn!(
                kind = "provider",
                attempts,
                peers,
                routing,
                %error,
                "{}",
                i18n::t("embedded-dht-publish-failed")
            );
            return;
        }
        debug!(
            kind = "provider",
            attempts,
            peers,
            routing,
            %error,
            "{}",
            i18n::t("embedded-dht-retrying")
        );
    }

    fn on_put_error(&mut self, error: &kad::PutRecordError, peers: usize, routing: usize) {
        let (replicated, needed) = match &error {
            kad::PutRecordError::QuorumFailed {
                success, quorum, ..
            }
            | kad::PutRecordError::Timeout {
                success, quorum, ..
            } => (success.len(), quorum.get()),
        };
        let key = error.key().to_vec();
        let attempts = match self.pending_puts.get_mut(&key) {
            Some(pending) => {
                pending.due = Some(tokio::time::Instant::now() + put_retry_delay(pending.attempts));
                pending.attempts
            }
            None => DHT_PUBLISH_WARN_ATTEMPTS,
        };
        if attempts >= DHT_PUBLISH_WARN_ATTEMPTS {
            warn!(
                kind = "record",
                replicated,
                needed,
                attempts,
                peers,
                routing,
                error = %format!("{error:#}"),
                "{}",
                i18n::t("embedded-dht-publish-failed")
            );
            return;
        }
        debug!(
            kind = "record",
            replicated,
            needed,
            attempts,
            peers,
            routing,
            error = %format!("{error:#}"),
            "{}",
            i18n::t("embedded-dht-retrying")
        );
    }
}

async fn run_swarm(
    mut swarm: Swarm<Behaviour>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut incoming: IncomingStreams,
    control: Control,
    store: Arc<BlockStore>,
    mut state: SwarmState,
) {
    let serve_slots = Arc::new(Semaphore::new(MAX_INBOUND_SERVES));
    let ready_deadline = tokio::time::sleep(DHT_READY_WAIT);
    tokio::pin!(ready_deadline);
    let mut retry_tick = tokio::time::interval(Duration::from_secs(1));
    retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            event = swarm.select_next_some() => state.on_event(event, &mut swarm),
            Some(command) = commands.recv() => state.on_command(command, &mut swarm),
            Some((peer, stream)) = incoming.next() => {
                mark_activity(&state.activity, peer);
                let Ok(slot) = Arc::clone(&serve_slots).try_acquire_owned() else {
                    debug!(
                        %peer,
                        "{}",
                        i18n::t("embedded-bitswap-stream-limit")
                    );
                    continue;
                };
                let mut control = control.clone();
                let store = Arc::clone(&store);
                let wants = Arc::clone(&state.wants);
                let activity = Arc::clone(&state.activity);
                tokio::spawn(async move {
                    let _slot = slot;
                    handle_inbound_stream(stream, peer, &mut control, &store, &wants, &activity)
                        .await;
                });
            }
            () = &mut ready_deadline, if !state.dht_ready => state.mark_dht_ready(&mut swarm),
            _ = retry_tick.tick() => {
                state.retry_due(&mut swarm);
                state.trim_connections(&mut swarm);
                state.relay_tick(&mut swarm);
            }
        }
    }
}

// ── Pending wants ───────────────────────────────────────────────────────────

/// How a wanted block was answered.
enum Delivery {
    Block(Vec<u8>),
    DontHave,
}

struct Waiter {
    peer: PeerId,
    reply: oneshot::Sender<Delivery>,
}

/// Blocks this node is waiting for, keyed by multihash bytes. Inbound Bitswap
/// streams deliver blocks and `DONT_HAVE` presences here; the fetch tasks wait
/// on their oneshot receiver.
#[derive(Default)]
struct Wants {
    inner: Mutex<HashMap<Vec<u8>, Vec<Waiter>>>,
}

struct WantGuard {
    wants: Arc<Wants>,
    key: Vec<u8>,
    peer: PeerId,
}

impl Drop for WantGuard {
    fn drop(&mut self) {
        self.wants.cancel(&self.key, self.peer);
    }
}

impl Wants {
    fn register(
        self: &Arc<Self>,
        cid: &Cid,
        peer: PeerId,
    ) -> (WantGuard, oneshot::Receiver<Delivery>) {
        let key = cid.hash().to_bytes();
        let (reply, reply_rx) = oneshot::channel();
        self.inner
            .lock()
            .expect("wants lock poisoned")
            .entry(key.clone())
            .or_default()
            .push(Waiter { peer, reply });
        let guard = WantGuard {
            wants: Arc::clone(self),
            key,
            peer,
        };
        (guard, reply_rx)
    }

    fn cancel(&self, key: &[u8], peer: PeerId) {
        let mut inner = self.inner.lock().expect("wants lock poisoned");
        if let Some(waiters) = inner.get_mut(key) {
            waiters.retain(|waiter| waiter.peer != peer);
            if waiters.is_empty() {
                inner.remove(key);
            }
        }
    }

    /// Whether this node currently has a pending want for `peer`.
    fn has_waiter(&self, peer: PeerId) -> bool {
        self.inner
            .lock()
            .expect("wants lock poisoned")
            .values()
            .any(|waiters| waiters.iter().any(|waiter| waiter.peer == peer))
    }

    /// Hand `data` to every waiter whose CID hashes to `data`. The hash check
    /// is the key lookup itself, so an unsolicited or corrupt block is simply
    /// dropped.
    fn deliver_block(&self, data: &[u8]) -> bool {
        let Ok(hash) = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &Sha256::digest(data)) else {
            return false;
        };
        let mut delivered = false;
        for waiter in self.take_waiters(&hash.to_bytes()) {
            delivered |= waiter.reply.send(Delivery::Block(data.to_vec())).is_ok();
        }
        delivered
    }

    fn deliver_dont_have(&self, cid: &Cid, peer: PeerId) {
        let key = cid.hash().to_bytes();
        let mut inner = self.inner.lock().expect("wants lock poisoned");
        let Some(waiters) = inner.get_mut(&key) else {
            return;
        };
        let (answered, remaining): (Vec<_>, Vec<_>) =
            waiters.drain(..).partition(|waiter| waiter.peer == peer);
        if remaining.is_empty() {
            inner.remove(&key);
        } else {
            *waiters = remaining;
        }
        drop(inner);
        for waiter in answered {
            let _ = waiter.reply.send(Delivery::DontHave);
        }
    }

    fn take_waiters(&self, key: &[u8]) -> Vec<Waiter> {
        self.inner
            .lock()
            .expect("wants lock poisoned")
            .remove(key)
            .unwrap_or_default()
    }
}

// ── Bitswap client ──────────────────────────────────────────────────────────

/// Log a failed peer fetch and schedule one retry when the failure may be
/// transient. A `DONT_HAVE` reply is definitive and not retried.
fn record_peer_failure(
    cid: &Cid,
    error: PeerFetchError,
    retried: &mut HashSet<PeerId>,
    retry: &mut Vec<PeerId>,
) {
    match error {
        PeerFetchError::DoesNotHave(peer) => debug!(
            %cid,
            %peer,
            reason = "dont-have",
            "{}",
            i18n::t("embedded-block-peer-failed")
        ),
        PeerFetchError::Failed { peer, error } => {
            debug!(
                %cid,
                %peer,
                error = %format!("{error:#}"),
                "{}",
                i18n::t("embedded-block-peer-failed")
            );
            if retried.insert(peer) {
                retry.push(peer);
            }
        }
    }
}

/// Why one peer did not deliver a block.
enum PeerFetchError {
    /// The peer explicitly replied `DONT_HAVE`; asking it again is pointless.
    DoesNotHave(PeerId),
    /// The want could not be sent, or the peer failed to answer in time.
    Failed { peer: PeerId, error: anyhow::Error },
}

/// Ask one peer for `cid` and wait for the block on the peer's reply stream.
async fn fetch_block_from_peer(
    control: &mut Control,
    wants: &Arc<Wants>,
    peer: PeerId,
    cid: Cid,
) -> std::result::Result<Vec<u8>, PeerFetchError> {
    let (guard, mut reply) = wants.register(&cid, peer);
    if let Err(error) = send_want(control, peer, &cid, false).await {
        // Another peer may already have delivered the block while this want
        // was being sent; use it if so.
        if let Ok(Delivery::Block(bytes)) = reply.try_recv() {
            return Ok(bytes);
        }
        drop(guard);
        return Err(PeerFetchError::Failed {
            peer,
            error: error.context(format!("sending a bitswap wantlist to {peer}")),
        });
    }
    let outcome = tokio::time::timeout(BITSWAP_PEER_TIMEOUT, reply).await;
    drop(guard);
    let _ = send_want(control, peer, &cid, true).await;
    match outcome {
        Ok(Ok(Delivery::Block(bytes))) => Ok(bytes),
        Ok(Ok(Delivery::DontHave)) => Err(PeerFetchError::DoesNotHave(peer)),
        Ok(Err(_)) => Err(PeerFetchError::Failed {
            peer,
            error: anyhow!("the bitswap reply for {cid} from {peer} was cancelled"),
        }),
        Err(_) => Err(PeerFetchError::Failed {
            peer,
            error: anyhow!(
                "{peer} did not deliver {cid} within {}s",
                BITSWAP_PEER_TIMEOUT.as_secs()
            ),
        }),
    }
}

// ── Bitswap inbound ─────────────────────────────────────────────────────────

/// Handle one inbound Bitswap stream: blocks and presences answer pending
/// wants, and wantlists are answered from the pinned local content.
async fn handle_inbound_stream(
    mut stream: libp2p::Stream,
    peer: PeerId,
    control: &mut Control,
    store: &BlockStore,
    wants: &Wants,
    activity: &Mutex<HashMap<PeerId, Instant>>,
) {
    loop {
        let message = match read_frame(&mut stream).await {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(error) => {
                debug!(
                    %peer,
                    error = %format!("{error:#}"),
                    "{}",
                    i18n::t("embedded-bitswap-stream-read-failed")
                );
                return;
            }
        };
        mark_activity(activity, peer);
        for block in message.payload {
            if let Some(data) = block.data {
                deliver_block(peer, wants, &data);
            }
        }
        for data in message.legacy_blocks {
            deliver_block(peer, wants, &data);
        }
        for presence in message.block_presences {
            if presence.presence_type == Some(1) {
                if let Some(cid) = presence
                    .cid
                    .and_then(|bytes| Cid::try_from(bytes.as_slice()).ok())
                {
                    wants.deliver_dont_have(&cid, peer);
                }
            }
        }
        if let Some(wantlist) = message.wantlist {
            answer_wantlist(control, peer, &wantlist, store).await;
        }
    }
}

fn deliver_block(peer: PeerId, wants: &Wants, data: &[u8]) {
    if !wants.deliver_block(data) {
        debug!(
            %peer,
            bytes = data.len(),
            "{}",
            i18n::t("embedded-bitswap-unsolicited-block")
        );
    }
}

/// Answer a peer's wantlist with pinned local content, sent on a fresh stream
/// so the peer's own reader loop sees it.
async fn answer_wantlist(
    control: &mut Control,
    peer: PeerId,
    wantlist: &Wantlist,
    store: &BlockStore,
) {
    let mut payload = Vec::new();
    let mut presences = Vec::new();
    for entry in &wantlist.entries {
        if entry.cancel == Some(true) {
            continue;
        }
        let Some(cid) = entry
            .block
            .as_ref()
            .and_then(|bytes| Cid::try_from(bytes.as_slice()).ok())
        else {
            continue;
        };
        let want_have = entry.want_type == Some(1);
        if store.is_served(&cid) {
            if want_have {
                presences.push(block_presence(&cid, 0));
            } else {
                match store.get_block(&cid) {
                    Ok(bytes) if bytes.len() <= MAX_SERVED_BLOCK_BYTES => {
                        payload.push(BitswapBlock {
                            prefix: Some(cid_prefix(&cid)),
                            data: Some(bytes),
                        });
                    }
                    Ok(_) => {
                        debug!(
                            %cid,
                            reason = "too-large",
                            "{}",
                            i18n::t("embedded-serve-skipped")
                        );
                        if entry.send_dont_have == Some(true) {
                            presences.push(block_presence(&cid, 1));
                        }
                    }
                    Err(error) => {
                        debug!(
                            %cid,
                            reason = "read-failed",
                            error = %format!("{error:#}"),
                            "{}",
                            i18n::t("embedded-serve-skipped")
                        );
                    }
                }
            }
        } else if entry.send_dont_have == Some(true) {
            debug!(
                %cid,
                reason = if store.has_block(&cid) {
                    "unreachable"
                } else {
                    "missing"
                },
                "{}",
                i18n::t("embedded-serve-skipped")
            );
            presences.push(block_presence(&cid, 1));
        }
    }
    if payload.is_empty() && presences.is_empty() {
        return;
    }
    let reply = BitswapMessage {
        payload,
        block_presences: presences,
        ..BitswapMessage::default()
    };
    if let Err(error) = send_message(control, peer, &reply).await {
        debug!(
            %peer,
            error = %format!("{error:#}"),
            "{}",
            i18n::t("embedded-bitswap-reply-failed")
        );
    }
}

fn block_presence(cid: &Cid, presence_type: i32) -> BlockPresence {
    BlockPresence {
        cid: Some(cid.to_bytes()),
        presence_type: Some(presence_type),
    }
}

/// A Block's CID prefix: version, codec, multihash code and multihash length,
/// each as an unsigned varint.
fn cid_prefix(cid: &Cid) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer = unsigned_varint::encode::u64_buffer();
    for value in [
        u64::from(cid.version()),
        cid.codec(),
        cid.hash().code(),
        u64::from(cid.hash().size()),
    ] {
        out.extend_from_slice(unsigned_varint::encode::u64(value, &mut buffer));
    }
    out
}

async fn send_want(control: &mut Control, peer: PeerId, cid: &Cid, cancel: bool) -> Result<()> {
    let message = BitswapMessage {
        wantlist: Some(Wantlist {
            entries: vec![WantEntry {
                block: Some(cid.to_bytes()),
                priority: Some(1),
                cancel: Some(cancel),
                want_type: Some(0),
                send_dont_have: Some(true),
            }],
            full: Some(true),
        }),
        ..BitswapMessage::default()
    };
    send_message(control, peer, &message).await
}

async fn send_message(control: &mut Control, peer: PeerId, message: &BitswapMessage) -> Result<()> {
    let mut stream = control
        .open_stream(peer, BITSWAP_PROTOCOL)
        .await
        .map_err(|error| anyhow!("opening a bitswap stream to {peer}: {error}"))?;
    write_frame(&mut stream, message)
        .await
        .context("writing a bitswap message")?;
    stream.close().await.context("closing the bitswap stream")?;
    Ok(())
}

// ── Bitswap wire format ─────────────────────────────────────────────────────
//
// Messages are varint-length-prefixed protobuf frames following the `boxo`
// `bitswap/message/pb/message.proto` schema (Bitswap 1.1.0 and 1.2.0). The
// `blocks` field (tag 2) is the deprecated Bitswap 1.0.0 raw-block list.

#[derive(Clone, PartialEq, prost::Message)]
struct BitswapMessage {
    #[prost(message, optional, tag = "1")]
    wantlist: Option<Wantlist>,
    #[prost(bytes = "vec", repeated, tag = "2")]
    legacy_blocks: Vec<Vec<u8>>,
    #[prost(message, repeated, tag = "3")]
    payload: Vec<BitswapBlock>,
    #[prost(message, repeated, tag = "4")]
    block_presences: Vec<BlockPresence>,
    #[prost(int32, optional, tag = "5")]
    pending_bytes: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Wantlist {
    #[prost(message, repeated, tag = "1")]
    entries: Vec<WantEntry>,
    #[prost(bool, optional, tag = "2")]
    full: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WantEntry {
    /// The raw CID bytes.
    #[prost(bytes = "vec", optional, tag = "1")]
    block: Option<Vec<u8>>,
    #[prost(int32, optional, tag = "2")]
    priority: Option<i32>,
    #[prost(bool, optional, tag = "3")]
    cancel: Option<bool>,
    /// 0 = want the block, 1 = want to know whether the peer has it.
    #[prost(int32, optional, tag = "4")]
    want_type: Option<i32>,
    #[prost(bool, optional, tag = "5")]
    send_dont_have: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct BitswapBlock {
    #[prost(bytes = "vec", optional, tag = "1")]
    prefix: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    data: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct BlockPresence {
    /// The raw CID bytes.
    #[prost(bytes = "vec", optional, tag = "1")]
    cid: Option<Vec<u8>>,
    /// 0 = have, 1 = do not have.
    #[prost(int32, optional, tag = "2")]
    presence_type: Option<i32>,
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &BitswapMessage,
) -> Result<()> {
    let bytes = message.encode_to_vec();
    let mut buffer = unsigned_varint::encode::usize_buffer();
    let length = unsigned_varint::encode::usize(bytes.len(), &mut buffer);
    writer.write_all(length).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<BitswapMessage>> {
    let mut length_bytes = [0u8; 10];
    let mut used = 0;
    loop {
        if used == length_bytes.len() {
            bail!("bitswap frame length prefix is too long");
        }
        let mut byte = [0u8; 1];
        match reader.read_exact(&mut byte).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && used == 0 => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        length_bytes[used] = byte[0];
        used += 1;
        if byte[0] & 0x80 == 0 {
            break;
        }
    }
    let (length, _) = unsigned_varint::decode::usize(&length_bytes[..used])
        .map_err(|error| anyhow!("invalid bitswap frame length prefix: {error}"))?;
    if length > MAX_FRAME_BYTES {
        bail!("bitswap frame of {length} bytes exceeds the {MAX_FRAME_BYTES}-byte limit");
    }
    let mut bytes = vec![0u8; length];
    reader.read_exact(&mut bytes).await?;
    BitswapMessage::decode(bytes.as_slice())
        .map(Some)
        .map_err(|error| anyhow!("invalid bitswap message: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(announce: Vec<String>) -> NetworkConfig {
        NetworkConfig {
            secret: [7u8; 32],
            bootstrap: Vec::new(),
            listen_port: 0,
            dht_server: false,
            announce,
        }
    }

    fn test_peer(seed: u8) -> PeerId {
        Keypair::ed25519_from_bytes([seed; 32])
            .expect("test keypair")
            .public()
            .to_peer_id()
    }

    fn ago(now: Instant, secs: u64) -> Instant {
        now.checked_sub(Duration::from_secs(secs))
            .expect("instant in the past")
    }

    #[test]
    fn put_retry_delay_doubles_and_caps_at_a_minute() {
        assert_eq!(put_retry_delay(1), Duration::from_secs(5));
        assert_eq!(put_retry_delay(2), Duration::from_secs(10));
        assert_eq!(put_retry_delay(3), Duration::from_secs(20));
        assert_eq!(put_retry_delay(4), Duration::from_secs(40));
        assert_eq!(put_retry_delay(5), DHT_PUBLISH_RETRY_MAX);
        assert_eq!(put_retry_delay(100), DHT_PUBLISH_RETRY_MAX);
    }

    #[test]
    fn connections_track_established_and_closed() {
        let first = test_peer(1);
        let second = test_peer(2);
        let now = Instant::now();
        let mut connections = Connections::default();

        connections.established(first, 1, now);
        connections.established(first, 2, now + Duration::from_secs(1));
        connections.established(second, 1, now + Duration::from_secs(2));
        assert_eq!(connections.total(), 3);

        connections.closed(first, 1);
        assert_eq!(connections.total(), 2);
        connections.closed(first, 0);
        connections.closed(second, 0);
        assert_eq!(connections.total(), 0);
    }

    #[test]
    fn prune_candidates_are_oldest_first_and_skip_kept_peers() {
        let oldest = test_peer(1);
        let kept = test_peer(2);
        let newest = test_peer(3);
        let now = Instant::now();
        let mut connections = Connections::default();

        connections.established(newest, 1, ago(now, 2));
        connections.established(oldest, 1, ago(now, 20));
        connections.established(kept, 2, ago(now, 10));

        let candidates = connections.prune_candidates(|peer| *peer == kept, now, Duration::ZERO);
        assert_eq!(candidates, vec![(oldest, 1), (newest, 1)]);
    }

    #[test]
    fn prune_candidates_skip_connections_within_grace() {
        let old = test_peer(1);
        let fresh = test_peer(2);
        let now = Instant::now();
        let mut connections = Connections::default();

        connections.established(old, 1, ago(now, 20));
        connections.established(fresh, 1, ago(now, 2));

        let candidates = connections.prune_candidates(|_| false, now, CONNECTION_GRACE);
        assert_eq!(candidates, vec![(old, 1)]);
    }

    #[test]
    fn bounded_store_evicts_third_party_provider_records_and_keeps_local_ones() {
        let local = test_peer(1);
        let remote = test_peer(2);
        let mut store = BoundedStore::with_max_keys(local, 2);
        for key in [b"k1".as_slice(), b"k2".as_slice(), b"k3".as_slice()] {
            store
                .add_provider(kad::ProviderRecord::new(
                    kad::RecordKey::new(&key),
                    remote,
                    Vec::new(),
                ))
                .expect("third-party provider record");
        }
        assert_eq!(store.providers(&kad::RecordKey::new(&b"k1")).len(), 0);
        assert_eq!(store.providers(&kad::RecordKey::new(&b"k2")).len(), 1);
        assert_eq!(store.providers(&kad::RecordKey::new(&b"k3")).len(), 1);

        store
            .add_provider(kad::ProviderRecord::new(
                kad::RecordKey::new(&b"klocal"),
                local,
                Vec::new(),
            ))
            .expect("local provider record");
        let local_providers = store.providers(&kad::RecordKey::new(&b"klocal"));
        assert_eq!(local_providers.len(), 1);
        assert_eq!(local_providers[0].provider, local);
    }

    #[test]
    fn bounded_store_evicts_third_party_value_records_and_keeps_local_ones() {
        let local = test_peer(1);
        let remote = test_peer(2);
        let mut store = BoundedStore::with_max_keys(local, 2);
        let insert = |store: &mut BoundedStore, key: &[u8], publisher: PeerId| {
            let mut record = Record::new(kad::RecordKey::new(&key), vec![1]);
            record.publisher = Some(publisher);
            store.put(record).expect("value record");
        };
        insert(&mut store, b"r1", remote);
        insert(&mut store, b"r2", remote);
        insert(&mut store, b"r3", remote);
        assert!(store.get(&kad::RecordKey::new(&b"r1")).is_none());
        assert!(store.get(&kad::RecordKey::new(&b"r2")).is_some());
        assert!(store.get(&kad::RecordKey::new(&b"r3")).is_some());

        insert(&mut store, b"rlocal", local);
        assert!(store.get(&kad::RecordKey::new(&b"rlocal")).is_some());
        assert!(store.get(&kad::RecordKey::new(&b"r2")).is_none());
    }

    #[test]
    fn dialable_external_addresses_are_public_dns_or_relayed() {
        let peer = test_peer(1);
        for address in [
            "/ip4/95.216.118.180/tcp/4001".to_string(),
            "/ip6/2a01:4f8::1/tcp/4001".to_string(),
            "/dns4/relay.example.com/tcp/4001".to_string(),
            format!("/ip4/95.216.118.180/tcp/4001/p2p/{peer}/p2p-circuit/p2p/{peer}"),
        ] {
            let address: Multiaddr = address.parse().expect("multiaddr");
            assert!(is_dialable_external(&address), "{address}");
        }
        for address in [
            "/ip4/10.11.12.138/tcp/4001",
            "/ip4/192.168.1.5/tcp/4001",
            "/ip4/100.64.0.1/tcp/4001",
            "/ip4/127.0.0.1/tcp/4001",
            "/ip4/0.0.0.0/tcp/4001",
            "/ip6/fdca:5c9:fbc7::892/tcp/4001",
            "/ip6/fe80::1/tcp/4001",
        ] {
            let address: Multiaddr = address.parse().expect("multiaddr");
            assert!(!is_dialable_external(&address), "{address}");
        }
    }

    #[test]
    fn relay_candidates_skip_rejected_relays() {
        let first = test_peer(1);
        let second = test_peer(2);
        let mut relay = RelayState::default();
        for peer in [first, second] {
            relay.candidates.push(RelayCandidate {
                peer,
                address: "/ip4/95.216.118.180/tcp/4001".parse().expect("multiaddr"),
            });
        }
        assert_eq!(relay.next_candidate().map(|(peer, _)| peer), Some(first));
        relay.rejected.insert(first);
        assert_eq!(relay.next_candidate().map(|(peer, _)| peer), Some(second));
        relay.rejected.insert(second);
        assert!(relay.next_candidate().is_none());
    }

    #[test]
    fn parse_multiaddrs_names_the_config_key_in_errors() {
        let parsed = parse_multiaddrs(
            &["/ip4/203.0.113.7/tcp/4011".to_string()],
            "ipfs_announce_addrs",
        )
        .unwrap();
        assert_eq!(parsed[0].to_string(), "/ip4/203.0.113.7/tcp/4011");

        let error =
            parse_multiaddrs(&["not a multiaddr".to_string()], "ipfs_announce_addrs").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("ipfs_announce_addrs"), "{message}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn announce_addrs_become_external_addresses() {
        let config = test_config(vec!["/ip4/203.0.113.7/tcp/4011".to_string()]);
        let SwarmParts { swarm, .. } = build_swarm(&config).expect("swarm");

        let announced: Vec<String> = swarm
            .external_addresses()
            .map(ToString::to_string)
            .collect();
        assert!(
            announced
                .iter()
                .any(|address| address == "/ip4/203.0.113.7/tcp/4011"),
            "{announced:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_info_reports_a_base58_peer_id_and_the_dialable_addrs() {
        let config = test_config(vec!["/ip4/203.0.113.7/tcp/4011".to_string()]);
        let SwarmParts { swarm, .. } = build_swarm(&config).expect("swarm");
        let expected = swarm.local_peer_id().to_base58();

        let root = crate::embedded::temp_root("peer-info");
        let store =
            Arc::new(BlockStore::open(&root, crate::embedded::Limits::default()).expect("store"));
        let network = Network::spawn(&config, store).expect("network");
        let info = network.peer_info();

        assert_eq!(info.peer_id, expected);
        assert_eq!(info.dht_mode, "client");
        assert_eq!(info.announce_addrs, vec!["/ip4/203.0.113.7/tcp/4011"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
