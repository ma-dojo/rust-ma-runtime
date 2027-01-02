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
//! The DHT runs in client mode by default (`embedded_dht_mode: client`): it
//! publishes this node's own IPNS records and provider announcements, and asks
//! other nodes for records and providers, but does not accept inbound DHT
//! queries or store third-party records. `embedded_dht_mode: server` opts in
//! to answering DHT queries.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use cid::multihash::Multihash;
use cid::Cid;
use libp2p::core::ConnectedPoint;
use libp2p::futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::futures::StreamExt;
use libp2p::identify;
use libp2p::identity::Keypair;
use libp2p::kad::{self, store::MemoryStore, Quorum, Record};
use libp2p::multiaddr::Protocol;
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder};
use libp2p_stream::{Control, IncomingStreams};
use prost::Message as _;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::store::{BlockStore, MULTIHASH_SHA2_256};

const KAD_PROTOCOL: StreamProtocol = StreamProtocol::new("/ipfs/kad/1.0.0");
const BITSWAP_PROTOCOL: StreamProtocol = StreamProtocol::new("/ipfs/bitswap/1.2.0");
const IDENTIFY_PROTOCOL: &str = "/ipfs/id/1.0.0";

/// A single Bitswap frame may not exceed this size. Content is chunked into
/// 256 KiB `UnixFS` blocks, so this is only a sanity bound for hostile peers.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// The largest block this node will hand to a peer. Refusing bigger blocks is
/// deliberate: the node serves its own pinned data, not arbitrary bulk content.
const MAX_SERVED_BLOCK_BYTES: usize = 4 * 1024 * 1024;

/// Inbound Bitswap streams served concurrently, across all peers.
const MAX_INBOUND_SERVES: usize = 64;

/// How long a single peer gets to answer a Bitswap wantlist.
const BITSWAP_PEER_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a block fetch waits for DHT providers and their replies.
const FETCH_TIMEOUT: Duration = Duration::from_secs(45);

/// How long a block fetch waits for a first peer connection at startup.
const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// How long an IPNS record lookup may take.
const RECORD_TIMEOUT: Duration = Duration::from_secs(30);

/// Replicate an IPNS record to at least three of the closest DHT peers.
const DHT_PUT_QUORUM: Quorum = Quorum::N(NonZeroUsize::new(3).expect("3 is non-zero"));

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
}

/// A handle to the running libp2p swarm task.
#[derive(Clone)]
pub struct Network {
    handle: tokio::runtime::Handle,
    commands: mpsc::UnboundedSender<Command>,
    control: Control,
    wants: Arc<Wants>,
}

impl Network {
    /// Start the libp2p swarm on the current Tokio runtime.
    pub fn spawn(config: &NetworkConfig, store: Arc<BlockStore>) -> Result<Self> {
        let (swarm, control, incoming) = build_swarm(config)?;
        let local_peer_id = *swarm.local_peer_id();
        let wants = Arc::new(Wants::default());
        let (commands, command_rx) = mpsc::unbounded_channel();
        tokio::spawn(run_swarm(
            swarm,
            command_rx,
            incoming,
            control.clone(),
            store,
            Arc::clone(&wants),
        ));

        info!(
            %local_peer_id,
            dht = if config.dht_server { "server" } else { "client" },
            bootstrap = config.bootstrap.len(),
            listen_port = config.listen_port,
            "embedded IPFS network started"
        );

        Ok(Self {
            handle: tokio::runtime::Handle::current(),
            commands,
            control,
            wants,
        })
    }

    /// Fetch a block from IPFS peers. Blocks the calling thread, so it is only
    /// usable from inside a multi-threaded Tokio runtime.
    pub fn fetch_block_blocking(&self, cid: &Cid) -> Result<Vec<u8>> {
        self.block_on(self.fetch_block(cid))?
    }

    /// Look up every IPNS record for `name_bytes` in the DHT. The caller
    /// verifies the returned records.
    pub fn ipns_records_blocking(&self, name_bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
        self.block_on(self.ipns_records(name_bytes))?
    }

    /// Replicate an IPNS record to the DHT. Best effort: failures are logged
    /// by the swarm task and the local record remains authoritative.
    pub fn publish_ipns_blocking(&self, name_bytes: &[u8], record: &[u8]) {
        let command = Command::PutRecord {
            key: ipns_key(name_bytes),
            value: record.to_vec(),
        };
        if let Err(error) = self.send(command) {
            warn!(error = %error, "could not replicate the IPNS record to the DHT");
        }
    }

    /// Announce this node as a provider of `cid`. Best effort.
    pub fn provide_blocking(&self, cid: &Cid) {
        let command = Command::Provide {
            key: cid.hash().to_bytes(),
        };
        if let Err(error) = self.send(command) {
            warn!(%cid, error = %error, "could not announce the block provider record");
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
        let mut set = JoinSet::new();
        let connected = self.connected_peers().await;
        let connected_count = connected.len();
        for peer in connected {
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
                break;
            }
            tokio::select! {
                () = &mut deadline => break,
                provider = providers.recv(), if !providers_done => match provider {
                    Some(peer) if tried.insert(peer) => {
                        provider_count += 1;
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
                        debug!(%cid, error = %format!("{error:#}"), "IPFS peer did not deliver block");
                    }
                    Some(Err(error)) => {
                        debug!(%cid, error = %error, "bitswap fetch task failed");
                    }
                    None => {}
                },
            }
        }
        bail!(
            "block {cid} is not in the local block store and no IPFS peer could provide it \
             (asked {connected_count} connected peer(s) and {provider_count} DHT provider(s))"
        )
    }

    fn spawn_fetch(&self, set: &mut JoinSet<Result<Vec<u8>>>, peer: PeerId, cid: Cid) {
        let mut control = self.control.clone();
        let wants = Arc::clone(&self.wants);
        set.spawn(async move {
            debug!(%peer, %cid, "requesting block from IPFS peer");
            fetch_block_from_peer(&mut control, &wants, peer, cid).await
        });
    }

    async fn ipns_records(&self, name_bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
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
        tokio::time::timeout(RECORD_TIMEOUT, collect)
            .await
            .map_err(|_| {
                anyhow!(
                    "timed out after {}s looking up the IPNS record",
                    RECORD_TIMEOUT.as_secs()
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

    /// Run a future to completion from synchronous code without stalling the
    /// runtime's worker threads (requires the multi-threaded scheduler).
    fn block_on<F: std::future::Future>(&self, future: F) -> Result<F::Output> {
        let current = tokio::runtime::Handle::try_current()
            .map_err(|_| anyhow!("embedded IPFS network operations require a Tokio runtime"))?;
        if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
            bail!("embedded IPFS network operations cannot block a current-thread Tokio runtime");
        }
        Ok(tokio::task::block_in_place(|| self.handle.block_on(future)))
    }
}

/// Build the swarm, register Bitswap, and connect to the bootstrap peers.
fn build_swarm(config: &NetworkConfig) -> Result<(Swarm<Behaviour>, Control, IncomingStreams)> {
    let keypair = Keypair::ed25519_from_bytes(config.secret)
        .map_err(|_| anyhow!("invalid Ed25519 IPNS secret for the IPFS peer identity"))?;
    let bootstrap = config
        .bootstrap
        .iter()
        .map(|raw| {
            raw.parse::<Multiaddr>()
                .with_context(|| format!("invalid embedded_bootstrap_peers entry {raw:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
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
        .with_behaviour(|key| {
            let peer_id = key.public().to_peer_id();
            let mut kad_config = kad::Config::new(KAD_PROTOCOL);
            kad_config.set_query_timeout(Duration::from_secs(20));
            let mut kad =
                kad::Behaviour::with_config(peer_id, MemoryStore::new(peer_id), kad_config);
            let mode = if dht_server {
                kad::Mode::Server
            } else {
                kad::Mode::Client
            };
            kad.set_mode(Some(mode));
            Behaviour {
                identify: identify::Behaviour::new(
                    identify::Config::new(IDENTIFY_PROTOCOL.to_string(), key.public())
                        .with_agent_version(format!("ma/{}", env!("CARGO_PKG_VERSION"))),
                ),
                kad,
                streams: libp2p_stream::Behaviour::new(),
            }
        })
        .context("initialising the IPFS swarm behaviour")?
        .with_swarm_config(|config| {
            config
                .with_idle_connection_timeout(Duration::from_secs(120))
                .with_max_negotiating_inbound_streams(64)
        })
        .build();

    let mut control = swarm.behaviour().streams.new_control();
    let incoming = control
        .accept(BITSWAP_PROTOCOL)
        .map_err(|_| anyhow!("the bitswap protocol is already registered"))?;

    for address in &bootstrap {
        let peer = address.iter().find_map(|protocol| match protocol {
            Protocol::P2p(peer) => Some(peer),
            _ => None,
        });
        if let Some(peer) = peer {
            swarm
                .behaviour_mut()
                .kad
                .add_address(&peer, dialable_address(address));
        }
        if let Err(error) = swarm.dial(address.clone()) {
            debug!(%address, %error, "could not dial bootstrap peer");
        }
    }
    if let Err(error) = swarm.behaviour_mut().kad.bootstrap() {
        debug!(%error, "DHT bootstrap has no known peers yet");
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

    Ok((swarm, control, incoming))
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

mod behaviour {
    // The derive expands `libp2p_stream`'s eventless handler call into
    // unreachable code; the generated `on_connection_handler_event` is never
    // reached for that behaviour, so silence the lint for this module.
    #![allow(unreachable_code)]

    use super::{identify, kad, MemoryStore, NetworkBehaviour};

    #[derive(NetworkBehaviour)]
    pub struct Behaviour {
        pub identify: identify::Behaviour,
        pub kad: kad::Behaviour<MemoryStore>,
        pub streams: libp2p_stream::Behaviour,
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

async fn run_swarm(
    mut swarm: Swarm<Behaviour>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut incoming: IncomingStreams,
    control: Control,
    store: Arc<BlockStore>,
    wants: Arc<Wants>,
) {
    let mut record_queries: HashMap<kad::QueryId, mpsc::UnboundedSender<Vec<u8>>> = HashMap::new();
    let mut provider_queries: HashMap<kad::QueryId, mpsc::UnboundedSender<PeerId>> = HashMap::new();
    let serve_slots = Arc::new(Semaphore::new(MAX_INBOUND_SERVES));

    loop {
        tokio::select! {
            event = swarm.select_next_some() => {
                handle_swarm_event(event, &mut swarm, &mut record_queries, &mut provider_queries);
            }
            Some(command) = commands.recv() => {
                handle_command(command, &mut swarm, &mut record_queries, &mut provider_queries);
            }
            Some((peer, stream)) = incoming.next() => {
                let Ok(slot) = Arc::clone(&serve_slots).try_acquire_owned() else {
                    debug!(%peer, "dropping inbound bitswap stream: too many concurrent streams");
                    continue;
                };
                let mut control = control.clone();
                let store = Arc::clone(&store);
                let wants = Arc::clone(&wants);
                tokio::spawn(async move {
                    let _slot = slot;
                    handle_inbound_stream(stream, peer, &mut control, &store, &wants).await;
                });
            }
        }
    }
}

fn handle_swarm_event(
    event: SwarmEvent<BehaviourEvent>,
    swarm: &mut Swarm<Behaviour>,
    record_queries: &mut HashMap<kad::QueryId, mpsc::UnboundedSender<Vec<u8>>>,
    provider_queries: &mut HashMap<kad::QueryId, mpsc::UnboundedSender<PeerId>>,
) {
    match event {
        SwarmEvent::NewListenAddr { address, .. } => {
            info!(%address, "embedded IPFS peer listening");
        }
        SwarmEvent::ListenerError { error, .. } => {
            warn!(error = %error, "embedded IPFS listener error");
        }
        SwarmEvent::ConnectionEstablished {
            peer_id, endpoint, ..
        } => {
            debug!(%peer_id, ?endpoint, "connected to IPFS peer");
            if let ConnectedPoint::Dialer { address, .. } = &endpoint {
                swarm
                    .behaviour_mut()
                    .kad
                    .add_address(&peer_id, dialable_address(address));
            }
        }
        SwarmEvent::ConnectionClosed {
            peer_id,
            num_established,
            cause,
            ..
        } => {
            debug!(%peer_id, num_established, ?cause, "IPFS peer disconnected");
        }
        SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
            debug!(?peer_id, error = %error, "outgoing IPFS connection failed");
        }
        SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received {
            peer_id,
            ..
        })) => {
            debug!(%peer_id, "identified IPFS peer");
        }
        SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
            id,
            result,
            ..
        })) => match result {
            kad::QueryResult::GetRecord(Ok(kad::GetRecordOk::FoundRecord(record))) => {
                if let Some(sink) = record_queries.get(&id) {
                    let _ = sink.send(record.record.value);
                }
            }
            kad::QueryResult::GetRecord(Ok(kad::GetRecordOk::FinishedWithNoAdditionalRecord {
                ..
            })) => {
                record_queries.remove(&id);
            }
            kad::QueryResult::GetRecord(Err(error)) => {
                record_queries.remove(&id);
                debug!(%error, "DHT record lookup finished without a record");
            }
            kad::QueryResult::GetProviders(Ok(kad::GetProvidersOk::FoundProviders {
                providers,
                ..
            })) => {
                if let Some(sink) = provider_queries.get(&id) {
                    for peer in providers {
                        let _ = sink.send(peer);
                    }
                }
            }
            kad::QueryResult::GetProviders(Ok(
                kad::GetProvidersOk::FinishedWithNoAdditionalRecord { .. },
            )) => {
                provider_queries.remove(&id);
            }
            kad::QueryResult::GetProviders(Err(error)) => {
                provider_queries.remove(&id);
                debug!(%error, "DHT provider lookup failed");
            }
            kad::QueryResult::PutRecord(Ok(outcome)) => {
                debug!(key = ?outcome.key, "DHT record replicated");
            }
            kad::QueryResult::PutRecord(Err(error)) => {
                warn!(%error, "DHT record replication failed");
            }
            kad::QueryResult::StartProviding(Ok(_)) => {
                debug!("DHT provider announcement complete");
            }
            kad::QueryResult::StartProviding(Err(error)) => {
                warn!(%error, "DHT provider announcement failed");
            }
            kad::QueryResult::RepublishRecord(Err(error)) => {
                warn!(%error, "DHT record re-publish failed");
            }
            kad::QueryResult::RepublishProvider(Err(error)) => {
                warn!(%error, "DHT provider re-announcement failed");
            }
            kad::QueryResult::Bootstrap(Err(error)) => {
                debug!(%error, "DHT bootstrap did not complete");
            }
            _ => {}
        },
        _ => {}
    }
}

fn handle_command(
    command: Command,
    swarm: &mut Swarm<Behaviour>,
    record_queries: &mut HashMap<kad::QueryId, mpsc::UnboundedSender<Vec<u8>>>,
    provider_queries: &mut HashMap<kad::QueryId, mpsc::UnboundedSender<PeerId>>,
) {
    match command {
        Command::ConnectedPeers(reply) => {
            let _ = reply.send(swarm.connected_peers().copied().collect());
        }
        Command::GetProviders { key, sink } => {
            let query = swarm
                .behaviour_mut()
                .kad
                .get_providers(kad::RecordKey::from(key));
            provider_queries.insert(query, sink);
        }
        Command::GetRecord { key, sink } => {
            let query = swarm
                .behaviour_mut()
                .kad
                .get_record(kad::RecordKey::from(key));
            record_queries.insert(query, sink);
        }
        Command::PutRecord { key, value } => {
            let record = Record::new(kad::RecordKey::from(key), value);
            if let Err(error) = swarm.behaviour_mut().kad.put_record(record, DHT_PUT_QUORUM) {
                warn!(%error, "DHT record publish failed");
            }
        }
        Command::Provide { key } => {
            if let Err(error) = swarm
                .behaviour_mut()
                .kad
                .start_providing(kad::RecordKey::from(key))
            {
                warn!(%error, "DHT provider announcement failed");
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

    /// Hand `data` to every waiter whose CID hashes to `data`. The hash check
    /// is the key lookup itself, so an unsolicited or corrupt block is simply
    /// dropped.
    fn deliver_block(&self, data: &[u8]) -> bool {
        let Ok(hash) = Multihash::<64>::wrap(MULTIHASH_SHA2_256, &Sha256::digest(data)) else {
            return false;
        };
        self.take_waiters(&hash.to_bytes())
            .into_iter()
            .any(|waiter| waiter.reply.send(Delivery::Block(data.to_vec())).is_ok())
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

/// Ask one peer for `cid` and wait for the block on the peer's reply stream.
async fn fetch_block_from_peer(
    control: &mut Control,
    wants: &Arc<Wants>,
    peer: PeerId,
    cid: Cid,
) -> Result<Vec<u8>> {
    let (guard, reply) = wants.register(&cid, peer);
    send_want(control, peer, &cid, false)
        .await
        .with_context(|| format!("sending a bitswap wantlist to {peer}"))?;
    let outcome = tokio::time::timeout(BITSWAP_PEER_TIMEOUT, reply).await;
    drop(guard);
    let _ = send_want(control, peer, &cid, true).await;
    match outcome {
        Ok(Ok(Delivery::Block(bytes))) => Ok(bytes),
        Ok(Ok(Delivery::DontHave)) => bail!("{peer} does not have block {cid}"),
        Ok(Err(_)) => bail!("the bitswap reply for {cid} from {peer} was cancelled"),
        Err(_) => bail!(
            "{peer} did not deliver {cid} within {}s",
            BITSWAP_PEER_TIMEOUT.as_secs()
        ),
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
) {
    loop {
        let message = match read_frame(&mut stream).await {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(error) => {
                debug!(%peer, error = %format!("{error:#}"), "bitswap stream read failed");
                return;
            }
        };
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
    if wants.deliver_block(data) {
        debug!(%peer, bytes = data.len(), "received wanted block over IPFS");
    } else {
        debug!(%peer, bytes = data.len(), "ignoring unsolicited bitswap block");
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
                        debug!(%cid, "not serving block: above the served block size limit");
                        if entry.send_dont_have == Some(true) {
                            presences.push(block_presence(&cid, 1));
                        }
                    }
                    Err(error) => {
                        debug!(%cid, error = %format!("{error:#}"), "reading pinned block failed");
                    }
                }
            }
        } else if entry.send_dont_have == Some(true) {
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
        debug!(%peer, error = %format!("{error:#}"), "sending a bitswap reply failed");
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
