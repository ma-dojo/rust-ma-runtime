# 間 Runtime (`ma`)

## Agent rules

- **Never modify files outside the current workspace without explicit user approval.** Always ask first.
- **Bump `debian/changelog` on every release.** `Cargo.toml`'s `version` and the
  top `debian/changelog` entry (`ma-runtime (x.y.z)`) must always name the same
  version. A release bumps both in the same commit; never tag a release whose
  Debian version is still the previous one. See [Releasing](#releasing).
- Write DRY, KISS code: avoid duplicated logic and prefer the simplest
  implementation that meets the requirement.

---

A lean daemon that exposes `/ma/inbox/0.0.1` (the obligatory actor channel)
plus optional `/ma/ipfs/0.0.1` and `/ma/crud/0.0.1` meta-services on behalf of
clients that cannot reach the Kubo RPC API directly (e.g. browser-based 間
actors). Content is served by an embedded, in-process IPFS/IPNS node by default
(or, optionally, by a host's Kubo daemon). It derives its own `did:ma` identity
at startup, publishes its own DID document, then handles these services over
iroh QUIC transport:

- **`/ma/inbox/0.0.1`** — required. Delivers every actor message (fragment →
  entity `on_message`; unfragmented `:ping` → `:pong`). There is no
  `/ma/rpc/0.0.1`.
- **`/ma/ipfs/0.0.1`** — optional (enabled by `ipfs_publisher: true` in config,
  default `true`); receives signed IPFS-publish requests and publishes `did:ma`
  DID documents to IPFS/IPNS via Kubo on behalf of the caller.
- **`/ma/crud/0.0.1`** — optional; the runtime's own maintenance interface
  (entities, kinds, config, ACL, groups) over the CRUD meta-protocol.

A minimal status HTTP server runs on `127.0.0.1:5003` (configurable).

## Design principles

- **No backward compatibility.** This is active development. Clean, simple code
  is preferred over compatibility shims for hypothetical users. Remove old forms
  without hesitation when a better design emerges.
- **British English for project-owned language.** Use British English in naming,
  code comments, docs, log/i18n keys, local protocol fields, and schema fields:
  `behaviour`, `authorise`, `authorised`, `authorisation`, `initialise`,
  `initialised`, `serialise`, `colour`, and `licence`. Keep externally mandated
  API names unchanged, such as Rust/serde `Serialize`/`Deserialize`, CSS
  `color`, HTTP/Web/API terms, crate names, and upstream protocol names.
- **One required service, optional meta-services.** `/ma/inbox/0.0.1` is always
  registered and is the only actor channel. `/ma/ipfs/0.0.1` and
  `/ma/crud/0.0.1` are optional meta-services (not actors). No gossip, no
  additional actor transport.
- **No local protocol code.** All publish logic, validation, secret-bundle
  handling, config, ACL, and transport are provided by the `ma-core` crate.
  Local code is nothing but glue.
- **Two content backends: embedded (default) and Kubo.** `ipfs_backend:
  embedded` runs a lean, in-process IPFS/IPNS/IPLD node (`src/embedded/`): a
  multihash block store, pins and GC, `UnixFS`, DAG-CBOR/IPLD, IPNS records, and
  a libp2p peer speaking Bitswap (`/ipfs/bitswap/1.2.0`) and the Kademlia DHT
  (`/ipfs/kad/1.0.0`). `ipfs_backend: kubo` keeps proxying every content
  operation to the Kubo RPC API at `kubo_rpc_url` (default
  `http://127.0.0.1:5001`), but it is **deprecated** and will be removed in a
  later release; the runtime logs a startup warning when it is selected.
  Background: <http://ipshipyard.com/blog/2026-the-end-of-ipfs-at-shipyard/>.
  Remote pinning works in both modes
  (`src/pinning.rs`): the `kubo` backend delegates to a service registered in
  Kubo by name, while the `embedded` backend speaks the IPFS Pinning Service
  API (PSA) directly using the service definition in the shared `pin.yaml`
  (`$XDG_CONFIG_HOME/ma/pin.yaml`, overridable with `pin_remote_file`), which
  holds every remote pinning setting; only `pin_remote_file` stays in `ma.yaml`.
  Both share one inline, name-scoped reconcile policy
  (dated managed name, `<name>~new` in-flight cleanup, confirm before removing
  stale records). There is no HTTP gateway in the runtime or in ma-core;
  `src/kubo.rs` is thin glue over Kubo RPC for the raw DAG block operations
  (`dag_put`, `dag_get`, pin management) that ma-core does not re-export.
  **Embedded mode never calls the Kubo RPC API**, not even as a fallback when
  Kubo happens to run on the same host: missing blocks and IPNS records are
  fetches blocks from IPFS peers or fail honestly.
  All runtimes on a machine share one content-addressed store — the Debian
  package sets `XDG_DATA_HOME=/var/lib`, giving `/var/lib/ma/ipfs`. The store
  holds no keys: only blocks, pin CIDs (named pins use a public `did:` name)
  and signed IPNS records. Blocks need no coordination, but the pin files and
  `gc()`'s reachability walk are whole-store state and run under an exclusive
  lock on `lock` in the store root, so concurrent runtimes cannot drop each
  other's pins or collect each other's pinned content.
- **Embedded node: lean, opt-in hosting.** Content is served over Bitswap for
  blocks reachable from this node's own pins only (never cached foreign
  blocks), capped at 4 MiB per block and 64 concurrent inbound streams. Every
  pinned root (and the IPNS target CID) is announced to the DHT as a provider
  record, with retries while it looks transient; the pinned roots are
  re-announced once on the first listen address, because a provider record
  published before the listener is up carries no dialable address. Established
  libp2p connections are capped (512 total, 448 inbound) and trimmed back to
  384, oldest first, when they reach 448, skipping bootstrap, mDNS and
  known-good peers, peers with a pending want, peers with recent Bitswap
  activity and connections younger than 10 s — so
  a seed whose inbound DHT peers fill the cap still has room for its own DHT
  dials and for clients fetching its content. The Kademlia record store is
  bounded and evicts third-party entries oldest-first, so the public DHT server
  flood cannot fill it, crowd out the runtime's own IPNS/provider records, or
  spam `MaxProvidedKeys` at info. A block
  that neither the local store nor any IPFS peer provides is fetched over an
  HTTP gateway (`ipfs_gateway_url`, default the bundled ma-core gateway) and
  verified against its CID before it is cached. IPNS records are replicated to
  the DHT (quorum 3). The DHT runs in **client mode by default**
  (`ipfs_dht_mode: client`): it publishes its own records/providers and
  queries others, but does not answer inbound DHT queries or store third-party
  records; `ipfs_dht_mode: server` opts in. The peer identity is the
  runtime's `ipns_secret_key`, so its libp2p PeerId equals its `did:ma` IPNS
  name. Local peers are found via mDNS and dialled directly; remote peers are
  found through DHT provider records and fetched with Bitswap. A node with no
  address a peer on another network can dial — behind NAT, or with
  `ipfs_swarm_port: 0` — reserves a slot on a circuit relay server (found via
  identify on the DHT-discovered close peers), announces the resulting
  `/p2p-circuit` address, and lets `DCUtR` upgrade the relayed connection to a
  direct one. This is Kubo's auto-relay, so no port forwarding is needed; a
  port-forwarded node behind NAT can still announce its dialable public
  address with `ipfs_announce_addrs`, which stops the relay search. Only
  dialable external addresses (public IP, DNS name, `/p2p-circuit`) are
  announced; private and loopback listen addresses never reach a provider
  record. DHT
  publications are deferred until
  bootstrap completes (or 15 s), because a put issued earlier cannot reach a
  quorum. A publication the DHT did not accept is retried with backoff capped at
  60 s until it succeeds — it is never dropped — and a failure is warned about
  once after four attempts, with the connected-peer and routing-table counts
  that explain it. Routine store, peer and DHT events are logged at `debug`; `info` is
  limited to startup and lifecycle, plus a publication that only completed
  after retries.
- **Entry/start room naming is world-profile owned.** The runtime does not
  write or interpret a manifest `start` key; `root` remains its default root
  config key (`{our_did}#root`). Lambda-ma's `#root` actor derives its
  `entrance` from its own `start` entity prop, and the lambda-ma bootstrap
  template seeds that prop with `#concourse`. `#concourse` is the conventional
  entry/`start` room fragment, distinct from `Construct` (capital C), the
  empty-room display name owned by the lambda-ma world profile
  (`lambda-ma/actors/room.ma`); do not conflate the two, and do not revert
  `#concourse` to `#construct`.
- **Entity lifecycle.** Every entity tracks a `Lifecycle` state (`new` →
  `running` | `error`; `stopped` on shutdown). `Lifecycle::New` is set on
  creation. After `init()` returns `:ok` the state becomes `Running`; a CBOR
  `[:error, reason]` reply sets it to `Error` (plugin still dispatchable for
  debug). `Stopped` is written to the manifest on clean shutdown only.
  Kinds without `init` in their API skip the call and start `Running` directly.
- **Parallel, phased entity startup.** All manifest entity nodes and kinds are
  fetched concurrently, then entities load in phases with bounded concurrency:
  native entities first (phase `0`, e.g. `#scheduler`), then Wasm entities
  grouped by the effective `attributes.boot_phase` non-negative integer in
  ascending order (entity overrides kind, default `2`; phase `1` is the
  conventional room phase). Each phase is a barrier so earlier phases are fully
  in `entity_registry` before later phases run `:init` (e.g. rooms before
  agents). Invalid `boot_phase` values are rejected on kind/entity CRUD upsert
  and kind overlays, and logged with a fallback to phase `2` at startup.
- **No lifecycle shortcuts for native entities.** `Evaluator::Native` means the
  implementation is compiled into the runtime; it does **not** mean the entity
  may bypass manifest loading, lifecycle stages, per-entity queues, ACLs, state
  save/restore, or kind metadata. Native entities must be loaded from
  `RuntimeManifest.entities` just like Extism entities, and statefulness must be
  derived from the referenced `KindNode` (`KindNode::plugin_kind()`), never from
  hardcoded knowledge about a specific native actor such as `#scheduler`.
- **Plugin evaluator: Extism, kept for its guest ABI.** Each `KindNode`
  carries an `Evaluator` field (default: `Extism`). Only `Extism` is
  implemented; `Native`, `Bash`, and `Lua` are reserved for future use.
  `load()` returns `Err` if asked to load a kind with an unsupported
  evaluator. Extism is kept **for its guest ABI and PDK ecosystem**, not for
  its runtime conveniences: the entity contract is two byte-oriented exports
  (`on_message` and `on_signal`) plus opt-in host functions, and official PDKs
  let ordinary users write their own kinds in Rust, Python, Go,
  JavaScript/TypeScript, C/C++, Zig, Java, and other languages. Its manifest
  URL/filesystem registry and variable store are unused: Wasm bytes are loaded
  directly via `Wasm::data`, and every host function is provided here. The
  `http` Cargo feature is enabled only so per-entity `Manifest.allowed_hosts`
  can permit Extism's built-in HTTP client; `register-http` and
  `register-filesystem` stay off, and there is no custom `ma_http` host
  function. Replacing Extism with a bespoke ABI would move that work onto
  plugin authors and require this project to invent, document, and maintain
  its own PDKs. Do not remove Extism without a concrete plugin-ecosystem
  migration plan.
- **Per-entity HTTP allowlist (`attributes.allowed_hosts`).** Entity-only by
  design: callers pass `entity.attributes` and never merge kind attributes,
  because kind attributes are shared across instances and kind upsert is only
  `CAP_CRUD` gated. The value is a JSON array of bare host names or Extism glob
  patterns (e.g. `api.example.com`, `*.example.com`), trimmed,
  lower-case-normalised, deduplicated in order, and restricted to ASCII
  alphanumerics plus `.`, `-`, `_`, `*`. Reject the bare wildcard `"*"`, URLs,
  ports, paths, whitespace, and query/fragment/userinfo. Absent or empty denies
  all (`Manifest.allowed_hosts` stays `None`). Valid values map to Extism's
  `Manifest.allowed_hosts`, matched against `url::Url::host_str()` only, via the
  built-in HTTP client enabled by the `http` Cargo feature — no custom host
  function.
- **ACL groups via the manifest `grp` registry.** Groups in `AclMap`s use the
  flat `+<name>` principal syntax (e.g. `+gurus`, `+owners`) — no nested path,
  no `#fragment`. `<name>` is looked up directly in `manifest.grp` (CRUD-
  addressed as `/grp/<name>`), an IPLD link to a plain `Vec<String>` of member
  DIDs. Resolution is a synchronous, in-memory `GroupCache` lookup (see
  `acl.rs`'s `GroupCache`/`new_group_cache`) — no actor dispatch, no async
  round-trip. `"owners"` is one ordinary entry in `grp`, resolved exactly
  like any other group; it is protected only against deletion (see
  `crud/grp.rs`), never resolved specially. There is no `#fragment`-actor-
  probe mechanism (the old `+#<fragment>`/`ma-set`/`query_actor_group`
  design) — it was removed as a fundamentally wrong conflation of "group"
  (a `+`-prefixed principal) with "local entity address" (a bare `#fragment`
  principal, which remains valid and unrelated, e.g. `#idjit: null`).
- **Keys in memory only.** IPNS private key material arriving in a request is
  used once and immediately zeroized (`zeroize`). The daemon's own keys live in
  an encrypted `SecretBundle` on disk, decrypted into memory at startup and
  never written out again. The ipns key bytes are also zeroized after the own
  DID document is published.
- **Own identity published at startup.** The daemon derives its `did:ma` from
  `ipns_secret_key` via `libp2p-identity`, builds a signed `Document` with
  `did_signing_key` and `did_encryption_key`, and publishes it through the
  active content backend (embedded node or Kubo) before accepting any
  connections. `ma-core` applies the configured IPFS timeout
  (`ipns_publish_timeout_secs` → `DidDocumentPublishOptions::timeout`) to every
  Kubo request of the publish, including `pin/add`. The publish is additionally
  retried with Fibonacci backoff while the failure looks transient (timeout,
  connection error, 5xx); real errors (key mismatch, rejected document) fail
  immediately. The overall work stays bounded by
  `did_document_publishing_timeout_secs`.
- **Strict input validation.** Every incoming CBOR envelope on `/ma/ipfs/0.0.1`
  carrying an identity-publish request is validated by
  `validate_identity_publish_request`, which parses the signed message, checks
  content-type, validates and verifies the DID document (including its proof
  signature), and asserts that the sender's IPNS identity matches the
  document's DID.
- **Replay protection.** A `ReplayGuard` (sliding 120-second window) is applied
  to `/ma/ipfs/0.0.1` messages before any processing.
- **ACL with deny-wins semantics.** An explicit `null` entry in the `AclMap`
  denies a principal and overrides any wildcard allow. Capabilities are plain
  strings in YAML sequences — `/ma/ipfs/0.0.1` requires `"ipfs"` for generic
  content storage (`application/vnd.ma.ipfs.request`) or `"identity-publish"`
  for DID-document publishing (`application/vnd.ma.identity.publish.request`).
  The actor inbox is not gated by a transport capability; per-actor verb ACLs
  are enforced on the receiving entity instead.
- **Manifest is the source of truth; ACLs are derivatives.** `RuntimeManifest`
  paths are canonical. ACLs must always be derived from and kept in sync with
  manifest data, never the reverse. Concretely:
  - `/grp/owners` (an entry in `manifest.grp`, an IPLD link to a `Vec<String>`
    document) is the authoritative owners list. `stats.owners` (the in-memory
    fast-path used by `is_owner()`) and the live root `AclMap` (via
    `grant_owners_in_acl`) are derived from it and must be updated whenever
    it changes.
  - On bootstrap: owners are written to `grp.owners` (`BootstrapRuntime.grp`)
    and, if present, injected into the published root ACL.
  - On startup: owners are merged from config.yaml, `/grp/owners`, and
    `--owner` CLI args (manifest takes precedence; the merged result is
    published back to `/grp/owners` if it introduced anything new).
  - On CRUD SET `/grp/owners`: `grant_owners_in_acl` and `stats.owners` are
    updated immediately (hot-swap, no restart needed) — see `crud/grp.rs`.
  - `/grp/owners` can never be deleted via CRUD (may be set to an empty
    list, but the entry itself must always exist) — enforced in
    `crud/grp.rs`.
  - Never read the ACL to discover owners — read `/grp/owners`.
- **Never default or fall back to open ACLs.** An empty `AclMap` (no entries)
  denies everyone. Code must never construct or substitute an open ACL
  (`{"*": ["*"]}`) as a fallback for a missing or unreadable ACL document.
  A missing ACL is a configuration error — fail loudly rather than silently
  opening access. The `:acl:` delete verb on the root ACL is therefore a no-op;
  to change the ACL, replace it with a new published CID via `:acl: <cid>`.
- **Actors communicate exclusively via message passing.** One entity plugin must
  never invoke another entity's handler directly. All inter-entity communication
  goes through the per-entity message queue. `ma_send` (fire-and-forget) is the
  only inter-actor primitive. There is no `ma_call` — synchronous request-reply
  between actors is not supported. Replies are ordinary messages matched by
  `reply_to` message-ID. This is not a style preference; it is the only
  architecture that scales to hundreds of thousands of entities.
- **Per-entity message queues.** Each entity has a dedicated `tokio::mpsc`
  channel. The inbox dispatch routes incoming messages non-blockingly to the
  correct entity channel. Each entity processes its own queue sequentially in a
  spawned tokio task. Entities never block one another.

## Dependencies

Only published crates — **never local paths**:

```toml
anyhow = "1"
axum = { version = "0.8", default-features = false, features = ["http1", "tokio", "json"] }
ciborium = "0.2"
clap = { version = "4", features = ["derive"] }
ma-core = { version = "^0.16", default-features = false, features = ["config", "kubo", "iroh", "acl"] }
reqwest = { version = "0.13", default-features = false, features = ["json", "multipart"] }
serde_json = "1"
noyalib = { version = "0.0.63", features = ["compat-serde-yaml"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal", "time", "sync"] }
tracing = "0.1"
zeroize = "1"
```

`ma-core` exposes everything this daemon uses for DID handling. The old
`ma-did` crate no longer exists — it was merged into `ma-core` — and must
never be added as a dependency.

### Outstanding RustSec advisories

`make audit` (`cargo audit --deny warnings`) is part of `make test`, and the
ignored advisories live in `.cargo/audit.toml`. Every entry there is an
**outstanding** advisory that is still present in `Cargo.lock`, not a
permanent exemption. They are listed here so they are not forgotten:

| Advisory | Crate | Why it is still ignored | Removal condition |
|----------|-------|-------------------------|-------------------|
| `RUSTSEC-2024-0436` | `paste` (unmaintained) | Build-time proc macro from `libp2p` → `if-watch` → `rtnetlink`/`netlink-proto` → `netlink-packet-core` 0.8.x; never linked into the binary. | `if-watch`/`rtnetlink` accepting `netlink-packet-core` 0.9+ (libp2p 0.57 / if-watch 3.2.2, both latest, pin 0.8.x) |
| `RUSTSEC-2026-0543` | `chrono` (unmaintained) | Required by `tokio-cron-scheduler` (via `croner`, `chrono-tz`) and, on Windows, `ma-core` → `iroh` → `netwatch` → `wmi`. | `tokio-cron-scheduler` (and that chain) moving off `chrono` |
| `RUSTSEC-2026-0555` | `chrono-tz` (unmaintained) | Transitive through `tokio-cron-scheduler`'s timezone support. | Same as `chrono` |

Rules:

- Do not add a new ignore without a real upstream blocker; fix by updating the
  dependency whenever a patched release exists.
- Whenever `libp2p`, `if-watch`, `tokio-cron-scheduler`, or `ma-core` is
  updated, re-check this list and drop any ignore whose removal condition is
  now met — from `.cargo/audit.toml` **and** from this table in the same
  commit.
- Update this table whenever the dependency chain or the latest published
  versions change, so the stated removal condition stays truthful.

### DID document publication

- Keep `ma-core` at `^0.16` or newer and use the published crate, never a
  committed path dependency.
- Build runtime documents with `SecretBundle::build_document` after
  canonicalising legacy bundle `created_at` values to RFC 3339 UTC whole
  seconds.
- Every direct Kubo publication path must decode, `validate()`, and `verify()`
  the final signed document before calling `IpfsDidPublisher::publish_document`.
- `createdAt` and `updatedAt` in published documents must use RFC 3339 UTC
  whole-second form such as `2026-08-08T12:34:56Z`.

## Configuration

The default slug is `ma`. Config, secret bundle, and log file
follow XDG paths via ma-core:

| File | Default path |
|------|-------------|
| Config | `$XDG_CONFIG_HOME/ma/ma.yaml` |
| Secret bundle | `$XDG_CONFIG_HOME/ma/ma.bin` |
| ACL | `$XDG_CONFIG_HOME/ma/ma.acl` (optional) |
| Pin config | `$XDG_CONFIG_HOME/ma/pin.yaml` (optional, shared; `pin_remote_file` overrides) |
| Log | `$XDG_DATA_HOME/ma/ma.log` |

`secret_bundle_passphrase` must be set (env `MA_SECRET_BUNDLE_PASSPHRASE`, or in the YAML config).

`kubo_rpc_url` defaults to `http://127.0.0.1:5001` (used by the `kubo`
backend only). The runtime writes `ma.yaml` only through
`config_file::save_config`, which strips the ma-core pin fields and, on the
`embedded` backend, the Kubo RPC settings.

### Embedded content node keys

These live in `config.extra` (plain YAML keys in `ma.yaml`):

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `ipfs_backend` | string | `embedded` | `embedded` or `kubo` |
| `ipfs_data_dir` | string | `$XDG_DATA_HOME/ma/ipfs` | Shared block store, pins and local IPNS records |
| `ipfs_max_store_bytes` | u64 | 256 MiB | Quota for cached (unpinned) blocks; pinned content is exempt |
| `ipfs_dht_mode` | string | `client` | `client` or `server` |
| `ipfs_bootstrap_peers` | list of multiaddrs | none | Extra peers to dial and use for DHT bootstrapping, added to the public `bootstrap.libp2p.io` peers; `[]` adds none (the public peers remain) |
| `ipfs_swarm_port` | u16 | `0` (dial-only) | TCP port to listen on for IPFS peers, e.g. `4011` (avoid Kubo's `4001`) |
| `ipfs_announce_addrs` | list of multiaddrs | none | Dialable external multiaddrs announced to IPFS peers instead of interface addresses, e.g. the port-forwarded public address behind NAT (`/ip4/203.0.113.7/tcp/4011`); a `/p2p/…` suffix is stripped; suppresses the automatic circuit relay reservation |
| `ipfs_gateway_url` | string | bundled ma-core gateway (`DEFAULT_IPFS_GATEWAY_URL`) | HTTP gateway consulted for a block that neither the local store nor any IPFS peer provides; empty, `none` or `off` disables the fallback |
| `pin_remote_file` | string | `$XDG_CONFIG_HOME/ma/pin.yaml` | Pointer to the shared remote pinning config file; relative paths resolve against the directory holding `ma.yaml` |

All remote pinning settings (`pin_remote`, `pin_remote_service`,
`pin_remote_api_url`, `pin_remote_api_secret`, `pin_remote_name`,
`pin_remote_overwrite`) live in the shared `pin.yaml`, not in `ma.yaml`; every
key carries the `pin_remote_` namespace it would have in `ma.yaml`, so the file
is a lift-out of those keys (remote pinning is its own concern, distinct from
any local pinning settings), and unknown keys are rejected. `pin_remote_file`
is the
only pin key that stays in `ma.yaml`. The file is
read-only input: the runtime never writes it. The ma-core
`pin_remote*`/`pin_overwrite` fields in `ma.yaml` are ignored, and the runtime
never writes them back when it saves `ma.yaml` (they exist only as read-only
input from `pin.yaml`). See
[Remote pinning](REFERENCE.md#remote-pinning). Keep that file mode `0600`.

### Config key categories

**`slug`** may be stored in `config.yaml`. The config path is selected before
YAML is loaded: `--config` wins, then `--slug` / `MA_SLUG`, then the default
slug. After that selected file is read, its `slug:` value sets the effective
runtime slug and derived defaults. YAML `slug` must never select, redirect, or
reload a config file; CLI/environment slug overrides it.

**Protected keys** — never exposed or writable via the CRUD config path:

| Key | Reason |
|-----|--------|
| `slug` | Runtime identity/default paths; set in config.yaml or before startup, never through CRUD |
| `secret_bundle` | Key material path — must not leak |
| `secret_bundle_passphrase` | Secret — must never be exposed |
| `config_path` | Internal path — not user-settable via CRUD |
| `global_key` | Daemon-local break-glass key — set only in `config.yaml`, injected into actor config, never readable or writable via CRUD |
| any key starting with `secret` | Blanket guard for future secret fields |

`global_key` is the world-profile break-glass key described by the lambda-ma
profile: a private room admits it, and a locked exit opens with it. It lives in
`config.extra` (so `save()` preserves it), but unlike the `DAEMON_CONFIG_KEYS`
it is not part of the CRUD surface. `public_plugin_config` injects it into the
guest config map under `global_key`, which `(ma-get-config-key "global_key")`
reads. It is a recovery gate for the administrator, not a cryptographic
boundary: any installed kind can read its own config map.

**Daemon config keys** — readable and writable via the CRUD config path
(`/config/<key>`); changes take effect immediately in memory and are saved to
`config.yaml`:

| Key | Type | Description |
|-----|------|-------------|
| `kubo_rpc_url` | string | Kubo RPC API URL (effective on next IPFS call; `kubo` backend only) |
| `kubo_key_alias` | string | IPNS key alias in Kubo |
| `log_level` | string | Log level for the log file |
| `log_level_stdout` | string | Log level for stdout |
| `did_refresh_interval_secs` | u64 | Interval for checking runtime-cached DID documents against IPFS (see `did_refresh_interval_secs` semantics in REFERENCE.md) |
| `log_file` | string or null | Path to log file |
| `root_cid` | string | Runtime manifest head CID; read at startup and updated whenever the head changes |

**Manifest config keys** — stored in the IPFS DAG (`manifest.config`), not in
`config.yaml`. These persist across restarts only because they live in IPFS.

| Key | Type | Description |
|-----|------|-------------|
| `root` | string | Default root entity DID-URL (`did:ma:<runtime>#root`), materialised at startup. |
| `i18n` | string | Active language BCP-47 tag (e.g. `nb`, `zh-Hans`) |
| other | any | Free-form runtime metadata |

Setting `i18n` via the CRUD config path (e.g. `/config/i18n: nb`) takes effect
immediately (calls `switch_lang()` to reload FTL translations in memory) and
persists to IPFS.

Startup head resolution order is `--root-cid`, `--bootstrap`, `root_cid` from
`config.yaml`, then runtime IPNS. Runtime manifest mutations advance the
in-memory head without rewriting `config.yaml`; the current `root_cid` is
saved after a successful periodic republish and during graceful shutdown.

### IPFS publisher toggle

Add to `~/.config/ma/ma.yaml` to disable the IPFS publisher service:

```yaml
ipfs_publisher: false
```

The key lives in `config.extra` (a YAML mapping, exposed by `ma-core` using
noyalib's `Mapping` type). Default is `true` (enabled) when the key is absent.

### Relay configuration

Add to `~/.config/ma/ma.yaml` to add iroh relay servers:

```yaml
relay_urls:
  - https://iroh-relay.bahner.com
```

The list is appended to iroh's default relay map, so the n0 relays remain
automatic fallbacks. iroh picks the lowest-latency healthy relay as its home
relay; there is no explicit priority ordering, and a relay that rate-limits
the endpoint is logged but not treated as failed. Startup-only: restart to
apply.

### First-time setup

```sh
ma --gen-headless-config
```

Generates a fresh `SecretBundle` with four random 32-byte keys (`iroh_secret_key`,
`ipns_secret_key`, `did_signing_key`, `did_encryption_key`), encrypts it with a
random passphrase, and writes both config and bundle to the XDG paths with mode
`0600`.

### Runtime

```sh
ma
# or with a custom local status bind address:
ma --status-bind 127.0.0.1:5004
```

## CLI flags

| Flag | Default | Description |
|------|---------|-------------|
| `--config <PATH>` | XDG default | Config file to load (`MA_CONFIG`) |
| `--bootstrap <YAML>` | — | Publish a bootstrap manifest and start from its root CID |
| `--poll-ms <MS>` | `100` | Service poll interval |
| `--status-bind <ADDR>` | `127.0.0.1:5003` | Status web server bind address |
| `--gen-headless-config` | — | Generate config + secret bundle and exit |

## ACL format

The root transport-gate ACL is published to IPFS and linked from the manifest
(`manifest.acl`, an `AclMap` CID). There is no ACL file on disk and no
`--acl-file` flag. An absent ACL is deny-all; the runtime never substitutes an
open ACL.

```yaml
acl:
  "+owners": ["*"]               # the /grp/owners list gets everything
  "*": [ipfs, identity-publish]  # everyone: IPFS store + DID publish
  "did:ma:alice": ["*"]          # alice: all capabilities
  "did:ma:bob": [ipfs]           # bob: IPFS store only, no DID publish
  "did:ma:eve":                  # null = explicit deny
```

Built-in capability strings:

| Capability | Required by |
|------------|-------------|
| `"crud"` | `/ma/crud/0.0.1` |
| `"ipfs"` | `/ma/ipfs/0.0.1` (generic content storage) |
| `"identity-publish"` | `/ma/ipfs/0.0.1` (DID-document publishing) |
| `"read"` | (reserved — future read-only access) |
| `"create"` / `"update"` / `"delete"` | Entity/kind management verbs |
| `"*"` | Wildcard — grants all capabilities when used in an Allow set |

Arbitrary capability strings are valid — entity ACLs use verb names such as
`":help"` or `":cron"`.

Rules:

- **Deny always wins** over wildcard allow. An explicit `null` entry (bare key,
  `key: ~`, or `key: null` in YAML) is an explicit deny.
- Direct principal lookup wins over the `"*"` wildcard.
- Fragment stripped from DID-URLs before lookup.
- Owners resolved from `/grp/owners` bypass the root transport gate and the CRUD
  gate unconditionally.
- The actor inbox is not gated by a transport capability; per-entity verb ACLs
  are enforced on the receiving entity.

## Status web server

Runs on `127.0.0.1:5003` (or `--status-bind`). Two endpoints:

| Endpoint | Content | Description |
|----------|---------|-------------|
| `GET /` | `text/html` | Human-friendly status page |
| `GET /status.json` | `application/json` | Compact JSON status object |

The JSON object contains:

```json
{
  "did": "did:ma:<ipns>",
  "config_path": "/home/user/.config/ma/ma.yaml",
  "endpoint_id": "<iroh-id>",
  "uptime_secs": 42,
  "ipfs_publisher": true,
  "ipfs_requests": 0,
  "ipfs": {
    "peer_id": "12D3KooW…",
    "listen_addrs": ["/ip4/203.0.113.7/tcp/4011"],
    "announce_addrs": ["/ip4/203.0.113.7/tcp/4011"],
    "dht_mode": "server"
  },
  "started_at": 1234567890
}
```

`/operator/…` assets are fetched from the manifest's `operator` source through
the active content backend and cached per `(source, path)` under
`$XDG_DATA_HOME/ma/operator-cache`; a failed fetch falls back to the last cached
copy. The embedded backend resolves `/ipfs/<cid>/…` and `/ipns/<name>/…`
subpaths through `UnixFS` directory links.

## Wire format rules

**All data over iroh transport is CBOR. No JSON is sent between peers.**

- Actor messages: CBOR atom (`:verb`) or array `[":verb", arg1, arg2, …]`.
- Replies: CBOR atom (`:pong`, `:ok`, `:error`) or tuple `[":ok", payload]` / `[":error", reason]`.
- Entity content in replies: CBOR-encoded `EntityNode` (same structure as
  stored in IPFS DAG-CBOR), never JSON.
- Entity definitions written by users in operator use **YAML** as the human-readable
  format. YAML is stored to IPFS via `dag_put` (DAG-CBOR), and the resulting
  CID is the canonical reference.

The one exception: Kubo's HTTP RPC API (`/api/v0/…`) speaks JSON. That is an
internal implementation detail of `crate::kubo` and is invisible to peers.

**Extism host-function traffic is a separate wire boundary from the above,
and is just raw bytes — not CBOR by default.** `extism-pdk`'s `#[host_fn]`
macro (guest side) serialises `String`/`Vec<u8>` arguments and return values
via `ToBytes`/`FromBytes`, both **identity** for those two types (raw UTF-8
bytes / raw bytes, no envelope of any kind). Any CBOR seen on a host
function's `input`/return bytes (e.g. `ma_set_state`) is a **calling-
convention choice made by that specific guest library** (Python actors
manually CBOR-encode via `cbor2` to match what `python-ma-actors`' actor
library expects), not something Extism or this runtime imposes. A Rust
guest calling a host function via the `#[host_fn]` macro (e.g. the
`lambda-ma/scheme-actor` guest) gets raw bytes both ways unless it manually
CBOR-encodes/decodes itself — **the host-side implementation of any given
host function must match whatever encoding its actual callers use**, not
assume CBOR uniformly. Mixing this up (host expects CBOR, guest sends raw
bytes, or vice versa) produces a wasm trap at call time with a generic
"error while executing" backtrace, not a clear encoding-mismatch error —
confirmed by hitting this exact bug once with `ma_ipfs_include` (host
originally assumed CBOR input; the Rust guest macro sends raw UTF-8; fixed
by reading `input` as `String::from_utf8` on the host side instead of
`from_cbor_bytes`).

`ma_random_bytes` follows that raw Extism boundary. Its input is a UTF-8
decimal byte count in the inclusive range `1..=256`; its output is exactly
that many raw bytes from the operating system CSPRNG. Invalid lengths fail,
and there is no weaker fallback. A kind must list `ma_random_bytes` in
`host_functions` before a guest may import it.

### COSE object signing — `ma_sign` and `ma_verify`

`ma_sign` and `ma_verify` also follow the raw-bytes boundary: input and output
are raw bytes, never CBOR envelopes imposed by Extism. A kind must list them in
`host_functions` before a guest may import them.

- **`ma_sign`** takes arbitrary data bytes and returns a tagged
  `COSE_Sign1`. The runtime sets the payload `issuer` to the calling entity's
  DID-URL (`did:ma:<runtime>#<fragment>`) and signs with the runtime DID's
  published `#sign` key. The guest cannot choose the issuer, and there are no
  per-entity keys or signing seeds. If the guest passes a CBOR value, it must
  encode it first; the runtime signs exactly the bytes it receives.
- **`ma_verify`** takes a tagged or untagged `COSE_Sign1` and returns the
  verified payload as a CBOR map `{ "issuer": text, "data": bstr }`. It
  verifies only the outer object; a nested `COSE_Sign1` stays opaque data for
  the guest to verify separately. When the protected `kid` names this
  runtime's DID, verification uses the in-memory signing key; otherwise the
  signer's DID document is resolved (10 s timeout) and the document is
  validated and proof-verified before the object is checked.
- Signing and verification are **not** automatic in actor dispatch. A signed
  object is ordinary message content; an entity decides explicitly when to
  call `ma_verify`. No MIME-type or verb triggers it.
- Because `issuer` names the host entity, a routed virtual member cannot claim
  its own issuer: the host's fragment signs. Per-member identities would
  require a separate signing design.

## Actor verb dispatch

Actor messages arrive over `/ma/inbox/0.0.1` as CBOR. A message addressed to a
fragment (`did:ma:<ipns>#<name>`) is routed to that entity's `on_message`; the
verb is the CBOR term's head (a `:`-prefixed text atom, or the first element of
an array). Unfragmented messages (bare `did:ma:<ipns>`) are reserved for
transport liveness: `:ping` → `:pong`. There is no dot-path grammar — entity,
kind, config, ACL, and group management live in the CRUD meta-service
(`/ma/crud/0.0.1`), not on the actor channel.

### `:ping`

`:ping` is transport liveness, never routed to an entity. The runtime replies
with `:pong` (reply `reply_to` set to the originating message ID), delivered via
`endpoint.outbox()`.

### Reply semantics

The runtime must **not** fabricate a reply for a crashed actor: on `on_message`
failure it logs the error and drops the message (Hewitt). Correlated replies
only originate from the actor's own `ma_reply`, or from the native `output`
reply and `#root :publish` paths. A reply is an ordinary message with
`reply_to` set, and the local and remote dispatch paths must both deliver it:
there is no local-only "reply waiter" special case.

### Routed virtual members (`routing` attribute)

Any kind or entity may declare a routing prefix:

```yaml
attributes:
  routing: gold-
```

The effective value is the entity's own `routing` attribute when present, else
the kind's. A non-empty prefix is validated to contain no `#`, `/` or
whitespace; invalid routing attributes are rejected on kind/entity CRUD upsert
and kind overlays before any reload. Duplicate prefixes are logged at startup
and resolve deterministically by entity name. The prefix is not a separate
kind: it is a runtime routing instruction.

Dispatch order for a fragment is:

1. exact `entities[fragment]`;
2. longest matching `routing` prefix (ties broken by entity name);
3. otherwise unknown entity.

An entity with a routing prefix is a **host** for virtual members. Messages to
`did:ma:<runtime>#<prefix><id>` are delivered to the host with `msg.to` intact;
the host's `on_message` branches on that target. Members have no `EntityNode`,
worker thread or mailbox — they are records in the host's own state. The host's
state persistence and ACL apply to the members.

A host may send as a member by setting the optional `sender` field on
`SendEnvelope` (`ma_send`) or `ReplyRequest` (`ma_reply`) to the bare member
fragment, e.g. `gold-123`. The runtime accepts it only when the fragment is the
plugin's own fragment or resolves to the plugin's routing prefix; otherwise the
envelope is dropped. The runtime signs/attributes the message as
`did:ma:<runtime>#gold-123`. Scheduled dispatch resolves a routed target to
its host while keeping `msg.to` intact; replies to `#scheduler` are
acknowledgements, not registrations.

### `#scheduler` — native schedule actor

`#scheduler` is a compiled-in native actor (not Wasm). Plugins register timed
dispatches by sending a CBOR array to `did:ma:<ipns>#scheduler` via `ma_send`.

**Wire format** — 4 required elements, optional extra args at position 5+:

```
[name,       ":cron",     spec_str,     verb_or_array, extra_args…]
[name,       ":interval", duration_str, verb_or_array, extra_args…]
[name,       ":at",       timestamp_secs, verb_or_array, extra_args…]
[name,       ":in",       duration_str, verb_or_array, extra_args…]
[name,       ":random",   max_secs_int, verb_or_array, extra_args…]
```

| Field | Type | Description |
|-------|------|-------------|
| name | text | caller-defined deterministic schedule name |
| type | text atom | `:cron`, `:interval`, `:at`, `:in`, or `:random` |
| spec | text / integer | cron string, duration string, Unix epoch seconds timestamp, or max_secs integer |
| verb_or_array | text atom or array | `":verb"` or `[":verb", arg1, …]` |
| extra_args… | any CBOR | optional positional args appended after the verb |

Dispatch target is always the sender's fragment (`msg.from`). Schedules are keyed
by `(msg.from, name)`, so re-registering the same name from the same sender
replaces the previous definition.

**Schedule types:**

| Type | Spec | Behaviour |
|------|------|-----------|
| `:cron` | 6-field cron `"sec min hour day month weekday"` | Fires on schedule indefinitely |
| `:interval` | Human duration: `"1h"`, `"30m"`, `"5s"`, `"2d12h"` | Fires every N seconds indefinitely |
| `:at` | Unix timestamp in seconds (integer) | Fires once; removed from registry after firing |
| `:in` | Human duration: `"1h"`, `"30m"`, `"5s"`, `"2d12h"` | Fires once after the delay; removed from registry after firing |
| `:random` | Max seconds (integer) | Fires after 1–N random seconds, then self-reschedules |

**Examples:**

```cbor
; Fire :tick on the calling entity every minute
["tick", ":cron", "0 * * * * *", ":tick"]

; Fire [:grow, "small plant+=1", "bigplant+=4"] every 30 minutes
["grow", ":interval", "30m", ":grow", "small plant+=1", "bigplant+=4"]

; Same, using array form for verb
["grow", ":interval", "30m", [":grow", "small plant+=1", "bigplant+=4"]]

; One-shot at a specific time (Unix epoch seconds)
["wake-once", ":at", 1748700000, ":wake"]

; One-shot after a relative delay
["timeout", ":in", "30s", ":timeout"]

; Random re-trigger within 5 minutes
["scratch", ":random", 300, ":scratch"]
```

**ACL:** Scheduled dispatch bypasses all ACL checks. The runtime is the trusted
caller. Schedules are not persisted — they must be re-registered on each startup,
typically from a plugin's `init()` when `lifecycle == "new"` or always on init.

## ma-core API used

| Purpose | Call |
|---------|------|
| Config + CLI | `Config::from_args(&args, MA_DEFAULT_SLUG)` |
| First-time config | `Config::gen_headless(&args, MA_DEFAULT_SLUG)` |
| Key material | `SecretBundle::load(path, passphrase)` |
| IPNS derivation | `libp2p_identity::ed25519::SecretKey::try_from_bytes` → `Keypair` → `PeerId::to_base58()` |
| Own DID document | `Document::new`, `SigningKey::from_private_key_bytes`, `EncryptionKey::from_private_key_bytes`, `VerificationMethod::new`, `document.sign`, `document.marshal` |
| iroh endpoint | `ma_core::new_ma_endpoint(iroh_secret_key)` |
| Register service | `endpoint.service(INBOX_PROTOCOL_ID)` + optional `endpoint.service(IPFS_PROTOCOL_ID)` / `endpoint.service(CRUD_PROTOCOL_ID)` |
| Kubo publisher | `IpfsDidPublisher::new(kubo_rpc_url)` |
| Kubo readiness | `publisher.wait_until_ready(attempts)` |
| Request validation | `validate_ipfs_publish_request(message_cbor)` |
| Publish | `publisher.publish_document(did_doc_json, ipns_key_b64)` |
| Replay guard | `ReplayGuard::default()` + `check_and_insert(&headers)` |
| ACL | `AclMap` (serde-deserialised from YAML) + `check_cap(acl, caller, cap)` |
| Outbox (pong) | `endpoint.outbox(&resolver, &sender_did, INBOX_PROTOCOL_ID).await` → `outbox.send(&msg)` |
| Resolver | `KuboDidResolver::new(kubo_rpc_url)` |
| COSE signing | `ma_core::cose::sign_as(&signing_key, issuer, data)` |
| COSE verification | `ma_core::cose::peek_signer` + `verify_with_key` / `verify_with_document` |

## Security notes

- `application/vnd.ma.identity.publish.request` payloads **must** be encrypted envelopes per
  the ma-spec (messaging-format.md §2.2.1). The iroh transport provides the
  encrypted channel; `validate_ipfs_publish_request` enforces content-type.
- The IPNS private key embedded in each `/ma/ipfs/0.0.1` request is the
  sender's full publishing authority over their DID. It is used once and
  zeroized immediately after the Kubo call.
- The daemon's own `ipns_secret_key` bytes are zeroized immediately after the
  own DID document is published at startup.
- The daemon carries no signing or encryption keys of its own beyond those
  needed for transport and its own DID identity — it cannot impersonate any
  other `did:ma` identity.
- `ma_sign` lends the runtime's `#sign` key to every loaded entity, but the
  issuer is always the calling entity's own DID-URL. A guest cannot name a
  different issuer, and the key never leaves the host. `ma_verify` trusts only
  an issuer whose resolved DID document is valid and proof-verified.
- Remote pinning credentials live in the shared `pin.yaml`, never in `ma.yaml`
  or `config.extra`, so one bearer token serves every runtime instance on the
  machine without appearing in the CRUD config surface.
- All files written by ma-core (config, bundle) use mode `0600`.
- The `iroh_secret_key` is only for the iroh QUIC transport layer; it is
  distinct from `ipns_secret_key` which roots the `did:ma` identity.

## Releasing

Every release touches **three** version places; missing the third is the
classic mistake (0.8.0 was tagged while `debian/changelog` still said 0.7.20,
so the `.deb` shipped with a stale version and the next release had to be
0.8.1):

1. `debian/changelog` — a new top entry, `ma-runtime (x.y.z) unstable;
   urgency=medium`, listing **all** user-visible changes since the previous
   entry, ending with `-- Name <email>  Day, DD Mon YYYY HH:MM:SS +nnnn`.
   Commit it before releasing (`cargo release` refuses a dirty tree).
2. `Cargo.toml` — `[package] version = "x.y.z"`, set by `cargo release`.
3. `Cargo.lock` — the `ma-runtime` entry's `version`, set by `cargo release`
   in the same commit.

Then `make release VERSION=patch` (or `minor`, `major`, or an explicit
`x.y.z`), which is `cargo release $(VERSION) --no-publish --execute`: it bumps
`Cargo.toml` and `Cargo.lock`, commits `chore: Release ma-runtime version
x.y.z`, creates the annotated tag `vx.y.z` and pushes. Nothing is published
to crates.io.

`debian/changelog` is the Debian package version source — nothing else in
`debian/` carries a version. `make check-version VERSION=...` (a prerequisite
of `make release`) derives the version the release will produce from the
current crate version and `VERSION`, and refuses to release unless the top
`debian/changelog` entry already names it. Check by hand with:

```sh
cargo pkgid | cut -d@ -f2 ; head -1 debian/changelog
```

If an earlier release was tagged without a changelog bump, roll the stale
unreleased entry's bullets into the new version's entry rather than keeping a
version in the changelog that was never released.

## Internationalisation — `src/i18n.rs` + `i18n/`

Translation strings use `key = value` lines only. No attributes, selectors, or
substitutions — all runtime keys are plain declarative log messages with no
`{ $var }` placeholders.

- `i18n/en.ftl` — **canonical source**; defines all keys.
- `i18n/*.ftl` — all other supported locales.
- Missing keys fall back to the key name string.
- Technical terms kept verbatim: DID, IPFS, IPNS, ACL, iroh, CID,
  `#root`, `/ma/ipfs/0.0.1`, `:ping`, `:pong`, Bootstrap, headless, Plugin,
  manifest.
- **When adding or changing any logged string**, update `i18n/en.ftl` first,
  then add/update the same key in every `i18n/*.ftl` file that exists.
  Never leave a key missing from any locale file.
- **NEVER copy English text into non-English locale files.** Every non-`en.ftl`
  file must have a genuine translation for every key. English text in a
  non-English `.ftl` file is worse than a missing key (which falls back to the
  key name string); it silently misleads users who do not read English.
  Translate properly or leave the key absent — never paste the English value.

### `lang-name` key

Every `i18n/*.ftl` file **must** contain a `lang-name` key whose value is the
language's own name for itself (autonym), e.g. `lang-name = Norsk bokmål`.

### Adding a new language

1. Create `i18n/<code>.ftl` with all keys from `i18n/en.ftl` translated,
   including `lang-name = <autonym>`.
2. Rebuild (`cargo build`). `build.rs` scans `i18n/*.ftl` and regenerates
   `BUNDLED_LANGS` automatically — no manual code change required.

`BUNDLED_LANGS` is written to `$OUT_DIR/bundled_langs.rs` and `include!`-ed
into `src/i18n.rs`. All FTL files in `i18n/` are compiled into the binary.

### Notable constructed / special languages

| Code | Language | Notes |
|------|----------|---------|
| `art-x-lyaric` | Dread Talk (Rasta) | BCP-47 private-use tag for Lyaric / Rastafarian Iyaric dialect |
| `qbc` | Belter Creole | The conlang from *The Expanse* (Belter lang); ISO 639-3 code `qbc` |
