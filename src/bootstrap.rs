//! Bootstrap: YAML → IPLD manifest + FTL locales → Kubo.
//!
//! Run once before starting the runtime:
//! ```sh
//! ma --gen-root-cid bootstrap.yaml
//! ```
//! CID for the runtime root manifest is written back to `config.yaml`.
//! Subsequent daemon starts load entities and locales from IPFS.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{anyhow, Context, Result};
use ma_core::ipfs::ipns_key_name_for_parts;
use noyalib::compat::serde_yaml;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::acl::AclMap;
use crate::content;
use crate::entity::Evaluator;
use crate::entity::{
    EntityNode, IpldLink, KindNode, KindRegistry, KindTree, PluginKind, RuntimeManifest,
};
use crate::plugin;

/// Today's UTC date suffix, giving each managed pin one daily backup.
fn utc_date_suffix() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "-{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

/// Append today's UTC date to a managed pin name.
fn daily_pin_name(base: impl Into<String>) -> String {
    format!("{}{}", base.into(), utc_date_suffix())
}

/// Default remote pin name for the runtime root manifest.
///
/// Date-stamped so each day keeps one backup. Within a day `pin_remote_overwrite`
/// replaces the earlier pin under the same name.
pub fn default_remote_root_pin_name(slug: &str) -> String {
    daily_pin_name(format!("ma-runtime-{slug}-root"))
}

/// Default remote pin name for the runtime's own DID document.
///
/// Distinct from [`default_remote_root_pin_name`] so that republishing the DID
/// document cannot evict the root manifest pin.
pub fn runtime_did_remote_pin_name(slug: &str) -> String {
    daily_pin_name(format!("ma-runtime-{slug}-did"))
}

/// Remote pin name for an owner DID document published through this runtime.
///
/// Uses the same short blake3 identity suffix as the agent's Kubo IPNS key
/// alias (`ma-agent-<digest>`), so the pin and the key share one recognisable
/// name. The date gives one backup per day, and same-day republications
/// replace the earlier pin.
pub fn owner_did_remote_pin_name(did: &str) -> String {
    let ipns_id = ma_core::Did::try_from(did).map_or_else(|_| did.to_owned(), |did| did.ipns);
    daily_pin_name(ipns_key_name_for_parts(&["agent"], &ipns_id))
}

/// A configured remote pin target: the managed pin name and overwrite policy
/// plus the service that holds the pin.
pub struct RemotePinTarget {
    pub name: String,
    pub overwrite: bool,
    pub service: crate::pinning::RemotePinService,
}

impl RemotePinTarget {
    /// Reconcile the managed pin under `self.name`.
    pub async fn replace(&self, cid: &str) -> Result<usize> {
        crate::pinning::replace_named_remote_pin(&self.service, &self.name, cid, self.overwrite)
            .await
    }

    /// Reconcile a managed pin under a caller-chosen name (owner DID documents
    /// derive their pin name from the publishing DID).
    pub async fn replace_named(&self, name: &str, cid: &str) -> Result<usize> {
        crate::pinning::replace_named_remote_pin(&self.service, name, cid, self.overwrite).await
    }
}

/// Path of the shared remote-pin service file.
///
/// `pin_remote_file` in `ma.yaml` wins; a relative path is resolved against the
/// directory holding that config file. Otherwise the default
/// `$XDG_CONFIG_HOME/ma/pin.yaml` (then `$HOME/.config/ma/pin.yaml`) is used.
fn pin_service_file_path(config: &ma_core::Config) -> Option<PathBuf> {
    let configured = config
        .extra
        .get("pin_remote_file")
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(configured) = configured {
        let path = PathBuf::from(configured);
        if path.is_absolute() {
            return Some(path);
        }
        return Some(
            config
                .config_path
                .as_deref()
                .and_then(Path::parent)
                .map_or_else(|| path.clone(), |dir| dir.join(&path)),
        );
    }
    if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(config_home).join("ma").join("pin.yaml"));
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("ma")
            .join("pin.yaml")
    })
}

/// Load the shared pin configuration. An explicitly configured
/// `pin_remote_file` must exist; the default path is optional.
fn pin_settings(config: &ma_core::Config) -> Result<Option<crate::pinning::PinSettings>> {
    let explicit = config
        .extra
        .get("pin_remote_file")
        .and_then(serde_yaml::Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let Some(path) = pin_service_file_path(config) else {
        return Ok(None);
    };
    match crate::pinning::PinSettings::load(&path)? {
        Some(settings) => Ok(Some(settings)),
        None if explicit => Err(anyhow!("pin_remote_file {} does not exist", path.display())),
        None => Ok(None),
    }
}

/// Resolved remote-pin setup from `pin.yaml`.
struct RemotePinSetup {
    service: crate::pinning::RemotePinService,
    configured_name: Option<String>,
    overwrite: bool,
}

/// Resolve the remote pinning service, managed-name base and overwrite policy
/// from the shared `pin.yaml`.
///
/// Every remote pinning setting comes from that file; `pin_remote` in
/// `ma.yaml` and the other ma-core pin fields are ignored. The `embedded`
/// backend needs `pin_remote_api_url` plus `pin_remote_api_secret`; the `kubo`
/// backend needs `pin_remote_service`.
fn remote_pin_setup(config: &ma_core::Config, embedded: bool) -> Option<RemotePinSetup> {
    let settings = match pin_settings(config) {
        Ok(Some(settings)) => settings,
        Ok(None) => return None,
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "{}",
                crate::i18n::t("bootstrap-remote-root-pin-misconfigured")
            );
            return None;
        }
    };
    if !settings.is_enabled() {
        return None;
    }
    let overwrite = settings.overwrite();
    let service = if embedded {
        settings
            .pin_remote_api_url
            .zip(settings.pin_remote_api_secret)
            .map(|(api_url, token)| crate::pinning::RemotePinService::PinningApi { api_url, token })
    } else {
        settings
            .pin_remote_service
            .map(|service| crate::pinning::RemotePinService::Kubo {
                kubo_url: config.kubo_rpc_url.clone(),
                service,
            })
    };
    let Some(service) = service else {
        tracing::warn!(
            "{}",
            crate::i18n::t("bootstrap-remote-root-pin-misconfigured")
        );
        return None;
    };
    Some(RemotePinSetup {
        service,
        configured_name: settings.pin_remote_name,
        overwrite,
    })
}

fn remote_pin_target_named(setup: RemotePinSetup, name: String) -> RemotePinTarget {
    RemotePinTarget {
        name,
        overwrite: setup.overwrite,
        service: setup.service,
    }
}

pub fn runtime_remote_pin_target(config: &ma_core::Config) -> Option<RemotePinTarget> {
    let setup = remote_pin_setup(config, crate::content::is_embedded())?;
    let name = setup.configured_name.as_deref().map_or_else(
        || default_remote_root_pin_name(&config.slug),
        daily_pin_name,
    );
    Some(remote_pin_target_named(setup, name))
}

pub fn runtime_did_remote_pin_target(config: &ma_core::Config) -> Option<RemotePinTarget> {
    let setup = remote_pin_setup(config, crate::content::is_embedded())?;
    let name = setup.configured_name.as_deref().map_or_else(
        || runtime_did_remote_pin_name(&config.slug),
        |base| daily_pin_name(format!("{base}-did")),
    );
    Some(remote_pin_target_named(setup, name))
}

pub async fn replace_remote_root_pin(
    remote_pin: Option<&RemotePinTarget>,
    new_cid: &str,
) -> Result<()> {
    let Some(remote) = remote_pin else {
        return Ok(());
    };
    let removed = remote
        .replace(new_cid)
        .await
        .context("creating remote root pin")?;
    tracing::info!(
        new = %new_cid,
        service = %remote.service.label(),
        name = %remote.name,
        removed,
        "{}",
        crate::i18n::t("bootstrap-remote-root-pin-confirmed")
    );
    Ok(())
}

// ── YAML bootstrap schema ─────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct BootstrapYaml {
    pub runtime: BootstrapRuntime,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BootstrapRuntime {
    #[serde(default)]
    pub kinds: BootstrapKindsDict,
    /// Root transport-gate ACL — inline `AclMap` published to IPFS at bootstrap.
    /// Controls who may use the IPFS and CRUD services.
    /// If absent, the runtime is deny-all until an owner sets a root ACL.
    #[serde(default)]
    pub acl: Option<AclMap>,
    /// Entities: bare name → inline entity descriptor.
    /// Bootstrap publishes each as a DAG-CBOR [`EntityNode`] and stores the CID
    /// in the manifest. Keys are bare names (e.g. `"fortune"`), not `#`-prefixed.
    #[serde(default)]
    pub entities: HashMap<String, BootstrapEntity>,
    /// Named ACL library: name → inline `AclMap` published to IPFS at bootstrap.
    /// Reference an ACL by name in an `EntityNode`'s `acl` field.
    #[serde(default)]
    pub acls: HashMap<String, AclMap>,
    /// Named group registry: name → inline flat DID list, published to IPFS
    /// at bootstrap. Referenced from any `AclMap` as principal `+<name>`.
    /// The `"owners"` entry (if present) is the runtime's authoritative
    /// owner list — same storage as any other group, no special field.
    #[serde(default)]
    pub grp: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapKind {
    /// IPLD link to the compiled Wasm module bytes shared by every entity of
    /// this kind. Absent for kinds where each entity supplies its own Wasm
    /// via `EntityNode.behaviour` instead (see `KindNode.cid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<IpldLink>,
    /// How the runtime executes Wasm bytes for this kind. YAML key is `type`.
    #[serde(rename = "type", default)]
    pub kind_type: crate::entity::Evaluator,
    /// Optional kind-level behaviour source text CID. For scriptable shared
    /// binary kinds, this source is loaded before per-entity behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behaviour: Option<IpldLink>,
    #[serde(default)]
    pub host_functions: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, serde_json::Value>,
    /// Optional base kind's protocol ID to inherit from — see
    /// `crate::entity::resolve_kind_extends` for merge semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
}

/// Flat map: protocol ID → kind descriptor.
/// Keys are full protocol ID strings, e.g. `/ma/stateless/python/0.0.1`.
pub type BootstrapKindsDict = BTreeMap<String, BootstrapKind>;

/// Entity entry in the bootstrap YAML — either a bare CID or an inline descriptor.
///
/// ```yaml
/// entities:
///   # pre-published EntityNode — just the CID:
///   rms: bafyreid...
///
///   # inline — bootstrap builds and publishes the EntityNode:
///   fortune:
///     kind: /ma/stateless/python/0.0.1
///     behaviour:
///       /: QmaBC...   # IPLD link to Wasm bytes
///     acl: open       # optional; empty = deny-all
/// ```
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BootstrapEntity {
    /// Pre-published [`EntityNode`] — the CID is stored directly in the manifest.
    Cid(String),
    /// Inline descriptor — bootstrap publishes the [`EntityNode`] to IPFS.
    Inline {
        /// Protocol ID of this entity's kind (e.g. `/ma/stateless/python/0.0.1`).
        kind: String,
        /// IPLD link to this entity's own behaviour source. For shared-binary
        /// scriptable kinds this text is appended after kind-level behaviour
        /// layers; for kinds with no shared `cid`, it is the entity's own
        /// Wasm binary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        behaviour: Option<IpldLink>,
        /// Named ACL reference resolved via `acls.<name>` in the manifest.
        /// Empty string = deny-all (fail-closed).
        #[serde(default)]
        acl: String,
        /// IPLD link to persisted initial state (stateful entities only).
        #[serde(default)]
        state: Option<IpldLink>,
        /// Entity-level attribute overrides, merged over the kind's own
        /// attributes (entity wins) — see `EntityNode::attributes`. E.g.
        /// `{"genesis": true}` marks this as a tree-root entity.
        #[serde(default)]
        attributes: std::collections::BTreeMap<String, serde_json::Value>,
        /// Opaque, persisted creation payload — see `EntityNode::init`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        init: Option<String>,
    },
}

// ── Result type ───────────────────────────────────────────────────────────────

/// Result of a successful bootstrap run.
#[derive(Debug)]
pub struct BootstrapResult {
    pub root_cid: String,
}

// ── Core bootstrap logic ──────────────────────────────────────────────────────

/// Parse `yaml_path`, publish all IPLD nodes and FTL files to Kubo,
/// and return the resulting CIDs.
pub async fn run_bootstrap(
    yaml_path: &std::path::Path,
    kubo_url: &str,
    runtime_config: BTreeMap<String, serde_yaml::Value>,
    active_lang: &str,
    old_root_cid: Option<&str>,
    remote_pin: Option<&RemotePinTarget>,
) -> Result<BootstrapResult> {
    let raw = std::fs::read_to_string(yaml_path)
        .with_context(|| format!("reading bootstrap file: {}", yaml_path.display()))?;
    let yaml: BootstrapYaml = serde_yaml::from_str(&raw).context("parsing bootstrap YAML")?;

    build_manifest(
        &yaml.runtime,
        kubo_url,
        runtime_config,
        active_lang,
        old_root_cid,
        remote_pin,
    )
    .await
}

pub async fn run_kinds_bootstrap(yaml_path: &std::path::Path, kubo_url: &str) -> Result<String> {
    let raw = std::fs::read_to_string(yaml_path)
        .with_context(|| format!("reading bootstrap file: {}", yaml_path.display()))?;
    let yaml: BootstrapYaml = serde_yaml::from_str(&raw).context("parsing bootstrap YAML")?;
    let kinds = publish_kinds(&yaml.runtime, kubo_url).await?;
    let cid = content::dag_put(kubo_url, &kinds)
        .await
        .context("dag_put kinds tree")?;
    content::pin_add(kubo_url, &cid)
        .await
        .context("pinning kinds tree")?;
    tracing::info!(kinds_cid = %cid, "{}", crate::i18n::t("bootstrap-kinds-tree-published"));
    Ok(cid)
}

#[derive(Debug, Clone)]
pub struct KindsOverlayResult {
    pub root_cid: String,
    pub changed_protocols: Vec<String>,
}

pub async fn apply_kinds_overlay(
    root_cid: &str,
    kinds_cid: &str,
    kubo_url: &str,
) -> Result<KindsOverlayResult> {
    let mut manifest: RuntimeManifest = content::dag_get(kubo_url, root_cid)
        .await
        .with_context(|| format!("fetching runtime manifest {root_cid}"))?;
    let kinds: KindTree = content::dag_get(kubo_url, kinds_cid)
        .await
        .with_context(|| format!("fetching kinds tree {kinds_cid}"))?;
    let changed_protocols = apply_kinds_tree_overlay(&mut manifest, &kinds, kubo_url).await?;
    if changed_protocols.is_empty() {
        return Ok(KindsOverlayResult {
            root_cid: root_cid.to_string(),
            changed_protocols,
        });
    }

    let new_root_cid = content::dag_put(kubo_url, &manifest)
        .await
        .context("dag_put root manifest after kinds overlay")?;
    if let Err(e) = content::pin_update(kubo_url, root_cid, &new_root_cid).await {
        tracing::warn!(
            old = %root_cid,
            new = %new_root_cid,
            error = %format!("{e:#}"),
            "{}",
            crate::i18n::t("bootstrap-kinds-overlay-pin-update-failed")
        );
    }
    tracing::info!(
        root_cid = %new_root_cid,
        changed = changed_protocols.len(),
        "{}",
        crate::i18n::t("bootstrap-kinds-overlay-published")
    );
    Ok(KindsOverlayResult {
        root_cid: new_root_cid,
        changed_protocols,
    })
}

pub async fn apply_kinds_tree_overlay(
    manifest: &mut RuntimeManifest,
    kinds: &KindTree,
    kubo_url: &str,
) -> Result<Vec<String>> {
    let mut candidate_manifest = manifest.clone();
    let mut overlay_kinds = Vec::new();
    for (protocol, link) in kinds.iter_protocols() {
        let raw_kind: KindNode = content::dag_get(kubo_url, &link.cid)
            .await
            .with_context(|| format!("fetching overlay kind {protocol}"))?;
        if raw_kind.protocol != protocol {
            return Err(anyhow!(
                "overlay kind protocol mismatch: tree has '{protocol}', node has '{}'",
                raw_kind.protocol
            ));
        }
        if let Err(error) = crate::entity::routing_prefix_from_attributes(&raw_kind.attributes) {
            return Err(anyhow!(
                "{}: {protocol}: {error}",
                crate::i18n::t("routing-prefix-invalid")
            ));
        }
        if let Err(error) = crate::entity::boot_phase_from_attributes(&raw_kind.attributes) {
            return Err(anyhow!(
                "{}: {protocol}: {error}",
                crate::i18n::t("boot-phase-invalid")
            ));
        }
        candidate_manifest
            .kinds
            .insert_protocol(&protocol, link.clone());
        overlay_kinds.push((protocol, link, raw_kind));
    }

    for (_, _, raw_kind) in &overlay_kinds {
        if raw_kind.extends.is_some() {
            crate::entity::resolve_kind_extends(kubo_url, &candidate_manifest, raw_kind.clone())
                .await?;
        }
    }

    let mut changed_protocols = Vec::new();
    for (protocol, link, _) in overlay_kinds {
        if manifest
            .kinds
            .get_protocol(&protocol)
            .is_none_or(|old| old.cid != link.cid)
        {
            changed_protocols.push(protocol.clone());
        }
        manifest.kinds.insert_protocol(&protocol, link.clone());
    }
    Ok(changed_protocols)
}

/// Build the full IPLD manifest and publish to Kubo. Returns root CID.
pub async fn build_manifest(
    cfg: &BootstrapRuntime,
    kubo_url: &str,
    mut runtime_config: BTreeMap<String, serde_yaml::Value>,
    active_lang: &str,
    old_root_cid: Option<&str>,
    remote_pin: Option<&RemotePinTarget>,
) -> Result<BootstrapResult> {
    let kinds = publish_kinds(cfg, kubo_url).await?;
    let entities_map = publish_entities(cfg, kubo_url).await?;
    let acls_map = publish_named_acls(cfg, kubo_url).await?;
    let grp_map = publish_groups(cfg, kubo_url).await?;
    let root_acl_link = publish_root_acl(cfg, kubo_url).await?;

    let i18n = crate::i18n::bundled_lang_map();
    if i18n.contains_key(active_lang) {
        runtime_config.insert(
            "i18n".to_string(),
            serde_yaml::Value::String(active_lang.to_string()),
        );
    }
    let root = RuntimeManifest {
        acl: root_acl_link,
        acls: acls_map,
        protocol: "/ma/runtime/0.1.0".to_string(),
        kinds,
        entities: entities_map,
        i18n,
        grp: grp_map,
        config: runtime_config,
    };
    let root_cid = content::dag_put(kubo_url, &root)
        .await
        .context("dag_put root manifest")?;
    tracing::info!(root_cid = %root_cid, "{}", crate::i18n::t("bootstrap-runtime-manifest-published"));

    if let Some(old) = old_root_cid {
        if let Err(e) = content::pin_update(kubo_url, old, &root_cid).await {
            tracing::warn!(
                old = %old,
                new = %root_cid,
                error = %format!("{e:#}"),
                "{}",
                crate::i18n::t("bootstrap-root-pin-update-failed")
            );
        }
    } else {
        content::pin_add(kubo_url, &root_cid)
            .await
            .context("pinning new root manifest")?;
    }
    // Pin locally before mirroring: the embedded node only announces (and
    // serves) pinned content, so a remote service cannot fetch the manifest
    // until the local pin exists.
    if let Err(error) = replace_remote_root_pin(remote_pin, &root_cid).await {
        tracing::warn!(
            root_cid = %root_cid,
            error = %format!("{error:#}"),
            "{}",
            crate::i18n::t("bootstrap-root-pin-replacement-failed")
        );
    }

    Ok(BootstrapResult { root_cid })
}

async fn publish_kinds(cfg: &BootstrapRuntime, kubo_url: &str) -> Result<KindTree> {
    let mut kinds = KindTree::default();
    for (protocol, bk) in &cfg.kinds {
        let node = KindNode {
            protocol: protocol.clone(),
            cid: bk.cid.clone(),
            kind_type: bk.kind_type.clone(),
            behaviour: bk.behaviour.clone(),
            behaviour_chain: Vec::new(),
            host_functions: bk.host_functions.clone(),
            attributes: bk.attributes.clone(),
            extends: bk.extends.clone(),
        };
        let cid = content::dag_put(kubo_url, &node)
            .await
            .with_context(|| format!("dag_put kind {protocol}"))?;
        tracing::info!(protocol = %protocol, cid = %cid, "{}", crate::i18n::t("bootstrap-kind-published"));
        kinds.insert_protocol(protocol, IpldLink::new(cid));
    }
    Ok(kinds)
}

async fn publish_entities(
    cfg: &BootstrapRuntime,
    kubo_url: &str,
) -> Result<HashMap<String, IpldLink>> {
    let mut entities_map: HashMap<String, IpldLink> = HashMap::new();
    for (name, be) in &cfg.entities {
        let link = match be {
            BootstrapEntity::Cid(cid) => {
                tracing::info!(name = %name, cid = %cid, "{}", crate::i18n::t("bootstrap-entity-registering-prepublished"));
                IpldLink::new(cid)
            }
            BootstrapEntity::Inline {
                kind,
                behaviour,
                acl,
                state,
                attributes,
                init,
            } => {
                // Validate that the entity's ACL name exists in the manifest
                // (if the entity specifies a non-empty ACL).
                if !acl.is_empty() && !cfg.acls.contains_key(acl.as_str()) {
                    let available: Vec<&String> = cfg.acls.keys().collect();
                    return Err(anyhow!(
                        "entity '{}' references unknown ACL '{}' (available: {})",
                        name,
                        acl,
                        available
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                let node = EntityNode {
                    kind: kind.clone(),
                    behaviour: behaviour.clone(),
                    acl: acl.clone(),
                    state: state.clone(),
                    parent: None,
                    label: None,
                    attributes: attributes.clone(),
                    init: init.clone(),
                    initialised: false,
                    reload_error: None,
                };
                let cid = content::dag_put(kubo_url, &node)
                    .await
                    .with_context(|| format!("dag_put entity {name}"))?;
                tracing::info!(name = %name, cid = %cid, "{}", crate::i18n::t("bootstrap-entity-published"));
                IpldLink::new(cid)
            }
        };
        entities_map.insert(name.clone(), link);
    }
    Ok(entities_map)
}

async fn publish_named_acls(
    cfg: &BootstrapRuntime,
    kubo_url: &str,
) -> Result<HashMap<String, IpldLink>> {
    let mut acls_map: HashMap<String, IpldLink> = HashMap::new();
    for (name, acl) in &cfg.acls {
        let cid = content::dag_put(kubo_url, acl)
            .await
            .with_context(|| format!("dag_put acl {name}"))?;
        tracing::info!(name = %name, cid = %cid, "{}", crate::i18n::t("bootstrap-acl-published"));
        acls_map.insert(name.clone(), IpldLink::new(cid));
    }
    Ok(acls_map)
}

async fn publish_groups(
    cfg: &BootstrapRuntime,
    kubo_url: &str,
) -> Result<HashMap<String, IpldLink>> {
    let mut grp_map: HashMap<String, IpldLink> = HashMap::new();
    for (name, members) in &cfg.grp {
        let cid = content::dag_put(kubo_url, members)
            .await
            .with_context(|| format!("dag_put group {name}"))?;
        tracing::info!(name = %name, cid = %cid, "{}", crate::i18n::t("bootstrap-group-published"));
        grp_map.insert(name.clone(), IpldLink::new(cid));
    }
    Ok(grp_map)
}

/// Publish the root transport-gate ACL with owner DIDs injected as `["*"]`.
async fn publish_root_acl(cfg: &BootstrapRuntime, kubo_url: &str) -> Result<Option<IpldLink>> {
    let mut root_acl: AclMap = cfg.acl.clone().unwrap_or_default();
    for owner in cfg.grp.get("owners").into_iter().flatten() {
        root_acl.insert(owner.clone(), crate::acl::CapabilityEntry::from_caps(["*"]));
    }
    let cid = content::dag_put(kubo_url, &root_acl)
        .await
        .context("dag_put root acl")?;
    tracing::info!(cid = %cid, "{}", crate::i18n::t("bootstrap-root-acl-published"));
    Ok(Some(IpldLink::new(cid)))
}

/// Export the current runtime manifest as a `BootstrapYaml` YAML string.
///
/// Fetches every linked IPLD node (kinds, entities, named ACLs, root ACL)
/// from Kubo and reconstructs the full bootstrap descriptor so it can be
/// edited and re-bootstrapped with `ma --gen-root-cid`.
pub async fn export_bootstrap_yaml(root_cid: &str, kubo_url: &str) -> Result<String> {
    let manifest: RuntimeManifest = content::dag_get(kubo_url, root_cid)
        .await
        .context("fetching root manifest")?;

    // Kinds: fetch each KindNode by CID.
    let mut kinds = BootstrapKindsDict::new();
    for (protocol, kind_link) in manifest.kinds.iter_protocols() {
        let node: KindNode = content::dag_get(kubo_url, &kind_link.cid)
            .await
            .with_context(|| format!("fetching kind {protocol}"))?;
        kinds.insert(
            protocol,
            BootstrapKind {
                cid: node.cid,
                kind_type: node.kind_type,
                behaviour: node.behaviour,
                host_functions: node.host_functions,
                attributes: node.attributes,
                extends: node.extends,
            },
        );
    }

    // Entities: fetch each EntityNode and reconstruct inline descriptor.
    let mut entities: HashMap<String, BootstrapEntity> = HashMap::new();
    for (name, link) in &manifest.entities {
        let node: EntityNode = content::dag_get(kubo_url, &link.cid)
            .await
            .with_context(|| format!("fetching entity {name}"))?;
        entities.insert(
            name.clone(),
            BootstrapEntity::Inline {
                kind: node.kind,
                behaviour: node.behaviour,
                acl: node.acl,
                state: node.state,
                attributes: node.attributes,
                init: node.init,
            },
        );
    }

    // Named ACLs: fetch each AclMap by CID.
    let mut acls: HashMap<String, AclMap> = HashMap::new();
    for (name, link) in &manifest.acls {
        let acl_map: AclMap = content::dag_get(kubo_url, &link.cid)
            .await
            .with_context(|| format!("fetching acl {name}"))?;
        acls.insert(name.clone(), acl_map);
    }

    // Named groups: fetch each flat DID list by CID.
    let mut grp: HashMap<String, Vec<String>> = HashMap::new();
    for (name, link) in &manifest.grp {
        let members: Vec<String> = content::dag_get(kubo_url, &link.cid)
            .await
            .with_context(|| format!("fetching group {name}"))?;
        grp.insert(name.clone(), members);
    }

    // Root transport-gate ACL.
    let acl: Option<AclMap> = if let Some(ref link) = manifest.acl {
        Some(
            content::dag_get(kubo_url, &link.cid)
                .await
                .context("fetching root acl")?,
        )
    } else {
        None
    };

    let yaml = BootstrapYaml {
        runtime: BootstrapRuntime {
            kinds,
            acl,
            entities,
            acls,
            grp,
        },
    };
    serde_yaml::to_string(&yaml).context("serializing bootstrap YAML")
}

// ── Startup entity loading ────────────────────────────────────────────────────

/// Fetch the `RuntimeManifest` at `root_cid`, load each entity plugin, and
/// insert them into `registry`.  Persists `lifecycle: running` back to IPFS
/// for every successfully loaded entity whose stored lifecycle differs.
/// Returns `(count, Some(new_root_cid))` when any entity nodes were updated,
/// or `(count, None)` when nothing changed.
pub struct LoadEntitiesArgs<'a> {
    pub root_cid: &'a str,
    pub kubo_url: &'a str,
    pub daemon_config: &'a ma_core::Config,
    pub our_did: &'a str,
    pub registry: &'a plugin::EntityRegistry,
    pub kind_registry: &'a KindRegistry,
    pub native_factories: &'a plugin::NativeFactories,
    pub envelope_tx: tokio::sync::mpsc::Sender<(String, crate::entity::SendEnvelope)>,
    pub iroh_node_id: &'a str,
    pub started_at: u64,
    pub signing_key: std::sync::Arc<ma_core::SigningKey>,
    pub resolver: std::sync::Arc<crate::doccache::RuntimeDidResolver>,
}

fn log_routing_prefix(
    routing_prefixes: &mut HashMap<String, String>,
    name: &str,
    kind_node: &KindNode,
    node: &EntityNode,
) {
    match crate::entity::routing_prefix_for(kind_node, node) {
        Ok(Some(prefix)) => {
            if let Some(existing) = routing_prefixes.insert(prefix.clone(), name.to_string()) {
                tracing::warn!(
                    prefix = %prefix,
                    first = %existing,
                    second = %name,
                    "duplicate routing prefix; the deterministic owner will be used"
                );
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                entity = %name,
                error = %format!("{error:#}"),
                "{}",
                crate::i18n::t("routing-prefix-invalid")
            );
        }
    }
}

/// Maximum number of entity plugins fetched and loaded concurrently at startup.
///
/// Every Wasm entity owns an OS thread and a reserved linear-memory address
/// range, so concurrency is bounded. Entity loads are dominated by IPFS
/// fetches and Wasm instantiation, so a small pipeline keeps startup close to
/// the slowest entity instead of the sum of all of them, while staying within
/// the shared content backend's request budget.
const ENTITY_LOAD_CONCURRENCY: usize = 16;

/// Shared, owned startup context handed to each concurrent entity load task.
struct LoadEnv {
    kubo_url: String,
    our_did: String,
    envelope_tx: tokio::sync::mpsc::Sender<(String, crate::entity::SendEnvelope)>,
    registry: plugin::EntityRegistry,
    iroh_node_id: String,
    started_at: u64,
    runtime_config: BTreeMap<String, String>,
    signing_key: Arc<ma_core::SigningKey>,
    resolver: Arc<crate::doccache::RuntimeDidResolver>,
    native_factories: plugin::NativeFactories,
}

/// One fetched entity, ready to be loaded.
struct LoadJob {
    name: String,
    node: EntityNode,
    kind_node: Arc<KindNode>,
}

/// Result of one entity load, applied to the manifest serially afterwards.
struct EntityLoadOutcome {
    name: String,
    node: EntityNode,
    kind_node: Arc<KindNode>,
    loaded: Option<LoadedEntity>,
}

async fn run_load_job(env: Arc<LoadEnv>, job: LoadJob) -> EntityLoadOutcome {
    let args = LoadEntityArgs {
        name: &job.name,
        node: &job.node,
        kind_node: &job.kind_node,
        our_did: &env.our_did,
        kubo_url: &env.kubo_url,
        envelope_tx: env.envelope_tx.clone(),
        registry: env.registry.clone(),
        iroh_node_id: &env.iroh_node_id,
        started_at: env.started_at,
        runtime_config: &env.runtime_config,
        signing_key: Arc::clone(&env.signing_key),
        resolver: Arc::clone(&env.resolver),
    };
    let loaded = if is_native_kind(&job.kind_node) {
        load_native_entity(args, &env.native_factories).await
    } else {
        load_wasm_entity(args).await
    };
    EntityLoadOutcome {
        name: job.name,
        node: job.node,
        kind_node: job.kind_node,
        loaded,
    }
}

/// Load a batch of entities with bounded concurrency.
async fn load_jobs_in_parallel(env: Arc<LoadEnv>, jobs: Vec<LoadJob>) -> Vec<EntityLoadOutcome> {
    let gate = Arc::new(Semaphore::new(ENTITY_LOAD_CONCURRENCY));
    let mut pending = JoinSet::new();
    for job in jobs {
        let env = Arc::clone(&env);
        let gate = Arc::clone(&gate);
        pending.spawn(async move {
            let _permit = gate.acquire_owned().await.ok()?;
            Some(run_load_job(env, job).await)
        });
    }
    let mut outcomes = Vec::new();
    while let Some(joined) = pending.join_next().await {
        match joined {
            Ok(Some(outcome)) => outcomes.push(outcome),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                error = %format!("{error:#}"),
                "{}",
                crate::i18n::t("entity-load-failed")
            ),
        }
    }
    outcomes
}

/// Fetch every manifest entity node and its kind concurrently, using the
/// kinds already hydrated into `kind_registry`.
async fn fetch_entity_kinds(
    manifest: Arc<RuntimeManifest>,
    kind_registry: KindRegistry,
    kubo_url: Arc<str>,
    entries: Vec<(String, IpldLink)>,
) -> Vec<(String, EntityNode, Arc<KindNode>)> {
    let gate = Arc::new(Semaphore::new(ENTITY_LOAD_CONCURRENCY));
    let mut pending = JoinSet::new();
    for (name, link) in entries {
        let manifest = Arc::clone(&manifest);
        let kind_registry = kind_registry.clone();
        let kubo_url = Arc::clone(&kubo_url);
        let gate = Arc::clone(&gate);
        pending.spawn(async move {
            let _permit = gate.acquire_owned().await.ok()?;
            load_entity_and_kind(&manifest, &kind_registry, &kubo_url, &name, &link)
                .await
                .map(|(node, kind_node)| (name, node, kind_node))
        });
    }
    let mut fetched = Vec::new();
    while let Some(joined) = pending.join_next().await {
        match joined {
            Ok(Some(item)) => fetched.push(item),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                error = %format!("{error:#}"),
                "{}",
                crate::i18n::t("bootstrap-entity-registry-fetch-failed")
            ),
        }
    }
    fetched.sort_by(|a, b| a.0.cmp(&b.0));
    fetched
}

pub async fn load_entities(args: LoadEntitiesArgs<'_>) -> (usize, Option<String>) {
    let LoadEntitiesArgs {
        root_cid,
        kubo_url,
        daemon_config,
        our_did,
        registry,
        kind_registry,
        native_factories,
        envelope_tx,
        iroh_node_id,
        started_at,
        signing_key,
        resolver,
    } = args;
    let manifest = match content::dag_get::<RuntimeManifest>(kubo_url, root_cid).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(
                root_cid = %root_cid,
                error = %format!("{e:#}"),
                "{}",
                crate::i18n::t("bootstrap-manifest-fetch-failed")
            );
            return (0, None);
        }
    };

    let kubo_url: Arc<str> = Arc::from(kubo_url);
    let manifest = Arc::new(manifest);
    let kind_count =
        hydrate_kind_registry(Arc::clone(&manifest), Arc::clone(&kubo_url), kind_registry).await;
    tracing::info!(count = %kind_count, "{}", crate::i18n::t("bootstrap-kind-registry-hydrated"));
    let runtime_config = crate::crud::config::public_plugin_config(&manifest, daemon_config);

    let mut entries: Vec<(String, IpldLink)> = manifest
        .entities
        .iter()
        .map(|(name, link)| (name.clone(), link.clone()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let fetched = fetch_entity_kinds(
        Arc::clone(&manifest),
        kind_registry.clone(),
        Arc::clone(&kubo_url),
        entries,
    )
    .await;

    let env = Arc::new(LoadEnv {
        kubo_url: kubo_url.to_string(),
        our_did: our_did.to_string(),
        envelope_tx,
        registry: registry.clone(),
        iroh_node_id: iroh_node_id.to_string(),
        started_at,
        runtime_config,
        signing_key,
        resolver,
        native_factories: native_factories.clone(),
    });

    let (native_jobs, phases) = group_load_jobs(fetched);
    let mut outcomes = load_jobs_in_parallel(Arc::clone(&env), native_jobs).await;
    for (_, jobs) in phases {
        outcomes.extend(load_jobs_in_parallel(Arc::clone(&env), jobs).await);
    }
    outcomes.sort_by(|a, b| a.name.cmp(&b.name));

    let mut manifest = Arc::try_unwrap(manifest).unwrap_or_else(|arc| (*arc).clone());
    apply_load_outcomes(&kubo_url, root_cid, &mut manifest, outcomes).await
}

/// Native entities (`#scheduler`) go first, then Wasm entities phase by phase.
/// Every phase is a barrier: all entities in an earlier phase are registered
/// before any entity in a later phase runs `:init` (rooms before agents).
/// Within a phase entities load concurrently.
fn group_load_jobs(
    fetched: Vec<(String, EntityNode, Arc<KindNode>)>,
) -> (Vec<LoadJob>, BTreeMap<u64, Vec<LoadJob>>) {
    let mut native_jobs = Vec::new();
    let mut phases: BTreeMap<u64, Vec<LoadJob>> = BTreeMap::new();
    for (name, node, kind_node) in fetched {
        let job = LoadJob {
            name,
            node,
            kind_node,
        };
        if is_native_kind(&job.kind_node) {
            native_jobs.push(job);
        } else {
            match crate::entity::boot_phase_for(&job.kind_node, &job.node) {
                Ok(phase) => phases.entry(phase).or_default().push(job),
                Err(error) => {
                    tracing::warn!(
                        name = %job.name,
                        error = %format!("{error:#}"),
                        "{}",
                        crate::i18n::t("boot-phase-invalid")
                    );
                    phases
                        .entry(crate::entity::DEFAULT_BOOT_PHASE)
                        .or_default()
                        .push(job);
                }
            }
        }
    }
    (native_jobs, phases)
}

/// Merge the load outcomes back into `manifest` and publish the updated
/// manifest, swapping the local root pin, when any entity node changed.
/// Remote publication is handled by explicit `#root:publish` or the periodic
/// republish task.
async fn apply_load_outcomes(
    kubo_url: &str,
    root_cid: &str,
    manifest: &mut RuntimeManifest,
    outcomes: Vec<EntityLoadOutcome>,
) -> (usize, Option<String>) {
    let mut loaded = 0usize;
    let mut manifest_updated = false;
    let mut routing_prefixes: HashMap<String, String> = HashMap::new();
    for outcome in outcomes {
        log_routing_prefix(
            &mut routing_prefixes,
            &outcome.name,
            &outcome.kind_node,
            &outcome.node,
        );
        if let Some(result) = outcome.loaded {
            if let Some(new_link) = result.initialised_link {
                manifest.entities.insert(outcome.name.clone(), new_link);
                manifest_updated = true;
            }
            loaded += 1;
        }
    }

    if !manifest_updated {
        return (loaded, None);
    }

    match content::dag_put(kubo_url, manifest).await {
        Ok(new_root) => {
            if let Err(e) = content::pin_update(kubo_url, root_cid, &new_root).await {
                tracing::warn!(old = %root_cid, new = %new_root, error = %format!("{e:#}"), "{}", crate::i18n::t("bootstrap-lifecycle-manifest-pin-update-failed"));
            }
            tracing::info!(root_cid = %new_root, "{}", crate::i18n::t("bootstrap-lifecycle-manifest-published"));
            (loaded, Some(new_root))
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "{}", crate::i18n::t("bootstrap-lifecycle-manifest-publish-failed"));
            (loaded, None)
        }
    }
}

async fn hydrate_kind_registry(
    manifest: Arc<RuntimeManifest>,
    kubo_url: Arc<str>,
    registry: &KindRegistry,
) -> usize {
    let gate = Arc::new(Semaphore::new(ENTITY_LOAD_CONCURRENCY));
    let mut pending = JoinSet::new();
    for (protocol, link) in manifest.kinds.iter_protocols() {
        let manifest = Arc::clone(&manifest);
        let kubo_url = Arc::clone(&kubo_url);
        let gate = Arc::clone(&gate);
        let cid = link.cid.clone();
        pending.spawn(async move {
            let _permit = gate.acquire_owned().await.ok()?;
            let raw_kind: KindNode = match content::dag_get(&kubo_url, &cid).await {
                Ok(k) => k,
                Err(e) => {
                    tracing::warn!(protocol = %protocol, cid = %cid, error = %format!("{e:#}"), "{}", crate::i18n::t("bootstrap-kind-registry-fetch-log-failed"));
                    return None;
                }
            };
            let kind_node = if raw_kind.extends.is_some() {
                match crate::entity::resolve_kind_extends(&kubo_url, &manifest, raw_kind).await {
                    Ok(k) => k,
                    Err(e) => {
                        tracing::warn!(
                            protocol = %protocol,
                            error = %format!("{e:#}"),
                            "{}",
                            crate::i18n::t("bootstrap-kind-registry-extends-failed")
                        );
                        return None;
                    }
                }
            } else {
                raw_kind
            };
            Some((protocol, kind_node))
        });
    }
    let mut hydrated = Vec::new();
    while let Some(joined) = pending.join_next().await {
        match joined {
            Ok(Some(item)) => hydrated.push(item),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                error = %format!("{error:#}"),
                "{}",
                crate::i18n::t("bootstrap-kind-registry-fetch-log-failed")
            ),
        }
    }
    let mut loaded = 0usize;
    for (protocol, kind_node) in hydrated {
        registry.write().await.insert(protocol, Arc::new(kind_node));
        loaded += 1;
    }
    loaded
}

async fn load_entity_and_kind(
    manifest: &RuntimeManifest,
    kind_registry: &KindRegistry,
    kubo_url: &str,
    name: &str,
    link: &IpldLink,
) -> Option<(EntityNode, Arc<KindNode>)> {
    let node: EntityNode = match content::dag_get(kubo_url, &link.cid).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(
                name = %name,
                cid = %link.cid,
                error = %format!("{e:#}"),
                "{}",
                crate::i18n::t("bootstrap-entity-registry-fetch-failed")
            );
            return None;
        }
    };

    // Reuse the kind hydrated into the registry, so entities sharing a kind
    // do not each refetch and re-resolve it. Fall back to fetching when
    // hydration could not load it.
    let hydrated_kind = kind_registry.read().await.get(&node.kind).cloned();
    if let Some(kind_node) = hydrated_kind {
        return Some((node, kind_node));
    }

    let Some(kind_link) = manifest.kinds.get_protocol(&node.kind).cloned() else {
        tracing::warn!(
            name = %name,
            kind = %node.kind,
            "{}",
            crate::i18n::t("bootstrap-entity-registry-kind-missing")
        );
        return None;
    };

    let raw_kind: KindNode = match content::dag_get(kubo_url, &kind_link.cid).await {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!(
                name = %name,
                kind = %node.kind,
                cid = %kind_link.cid,
                error = %format!("{e:#}"),
                "{}",
                crate::i18n::t("bootstrap-entity-registry-kind-fetch-failed")
            );
            return None;
        }
    };

    let kind_node = if raw_kind.extends.is_some() {
        match crate::entity::resolve_kind_extends(kubo_url, manifest, raw_kind).await {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    name = %name,
                    kind = %node.kind,
                    error = %format!("{e:#}"),
                    "{}",
                    crate::i18n::t("bootstrap-entity-registry-kind-extends-failed")
                );
                return None;
            }
        }
    } else {
        raw_kind
    };

    Some((node, Arc::new(kind_node)))
}

fn is_native_kind(kind_node: &KindNode) -> bool {
    kind_node.kind_type == Evaluator::Native
}

struct LoadEntityArgs<'a> {
    name: &'a str,
    node: &'a EntityNode,
    kind_node: &'a KindNode,
    our_did: &'a str,
    kubo_url: &'a str,
    envelope_tx: tokio::sync::mpsc::Sender<(String, crate::entity::SendEnvelope)>,
    registry: plugin::EntityRegistry,
    iroh_node_id: &'a str,
    started_at: u64,
    runtime_config: &'a std::collections::BTreeMap<String, String>,
    signing_key: std::sync::Arc<ma_core::SigningKey>,
    resolver: std::sync::Arc<crate::doccache::RuntimeDidResolver>,
}

struct LoadedEntity {
    initialised_link: Option<IpldLink>,
}

async fn load_wasm_entity(args: LoadEntityArgs<'_>) -> Option<LoadedEntity> {
    let init_payload = args.node.init.as_ref().map(|s| s.as_bytes().to_vec());
    match plugin::EntityPlugin::load_with_fibonacci_backoff(plugin::LoadArgs {
        fragment: args.name.to_string(),
        node: args.node,
        kind_node: args.kind_node,
        our_did: args.our_did,
        kubo_url: args.kubo_url,
        envelope_tx: args.envelope_tx.clone(),
        entity_registry: args.registry.clone(),
        iroh_node_id: args.iroh_node_id,
        started_at: args.started_at,
        runtime_config: args.runtime_config.clone(),
        init_payload,
        signing_key: std::sync::Arc::clone(&args.signing_key),
        resolver: std::sync::Arc::clone(&args.resolver),
    })
    .await
    {
        Ok((ep, lifecycle)) => {
            tracing::info!(name = %args.name, lifecycle = %lifecycle, "{}", crate::i18n::t("entity-loaded"));
            let mut node = args.node.clone();
            if let Ok(Some(cid)) = ep.trigger_save(args.kubo_url).await {
                node.state = Some(IpldLink::new(cid));
            }
            let updated_link = persist_initialised_transition(&args, &node, &lifecycle).await;
            args.registry
                .write()
                .await
                .insert(args.name.to_string(), Arc::new(ep));
            Some(LoadedEntity {
                initialised_link: updated_link,
            })
        }
        Err(e) => {
            tracing::warn!(name = %args.name, error = %format!("{e:#}"), "{}", crate::i18n::t("entity-load-failed"));
            None
        }
    }
}

async fn load_native_entity(
    args: LoadEntityArgs<'_>,
    native_factories: &plugin::NativeFactories,
) -> Option<LoadedEntity> {
    let Some(factory) = native_factories.get(&args.kind_node.protocol) else {
        tracing::warn!(name = %args.name, kind = %args.kind_node.protocol, "Native kind has no registered runtime implementation");
        return None;
    };

    let init_state = load_initial_state(args.node, args.kind_node, args.kubo_url).await;
    let init_payload = args.node.init.as_ref().map(|s| s.as_bytes().to_vec());
    match plugin::EntityPlugin::new_native(
        args.name.to_string(),
        args.node,
        args.kind_node,
        factory(),
        init_state,
        init_payload,
    ) {
        Ok((ep, lifecycle)) => {
            tracing::info!(name = %args.name, lifecycle = %lifecycle, "{}", crate::i18n::t("entity-loaded"));
            let mut node = args.node.clone();
            if let Ok(Some(cid)) = ep.trigger_save(args.kubo_url).await {
                node.state = Some(IpldLink::new(cid));
            }
            let updated_link = persist_initialised_transition(&args, &node, &lifecycle).await;
            args.registry
                .write()
                .await
                .insert(args.name.to_string(), Arc::new(ep));
            Some(LoadedEntity {
                initialised_link: updated_link,
            })
        }
        Err(e) => {
            tracing::warn!(name = %args.name, error = %format!("{e:#}"), "{}", crate::i18n::t("entity-load-failed"));
            None
        }
    }
}

async fn load_initial_state(node: &EntityNode, kind_node: &KindNode, kubo_url: &str) -> Vec<u8> {
    if kind_node.plugin_kind() != PluginKind::Stateful {
        return Vec::new();
    }
    match &node.state {
        Some(link) => content::cat_bytes(kubo_url, &link.cid)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

async fn persist_initialised_transition(
    args: &LoadEntityArgs<'_>,
    node: &EntityNode,
    lifecycle: &crate::entity::Lifecycle,
) -> Option<IpldLink> {
    if lifecycle != &crate::entity::Lifecycle::Running {
        return None;
    }

    let mut updated = node.clone();
    let state_changed = args.node.state.as_ref().map(|l| l.cid.as_str())
        != updated.state.as_ref().map(|l| l.cid.as_str());
    let initialised_changed = !args.node.initialised;
    if initialised_changed {
        updated.initialised = true;
    }
    if !initialised_changed && !state_changed {
        return None;
    }
    match content::dag_put(args.kubo_url, &updated).await {
        Ok(new_cid) => {
            tracing::debug!(name = %args.name, cid = %new_cid, "{}", crate::i18n::t("bootstrap-entity-lifecycle-updated"));
            Some(IpldLink::new(new_cid))
        }
        Err(e) => {
            tracing::warn!(name = %args.name, error = %format!("{e:#}"), "{}", crate::i18n::t("bootstrap-entity-lifecycle-update-failed"));
            None
        }
    }
}

// ── Graceful shutdown: persist entity states ──────────────────────────────────
/// Persist every entity's shutdown state and publish one serialised root
/// manifest update. Logs progress at `info` level with per-entity phases.
/// Returns the new root CID on success.
pub async fn save_all_entity_states(
    manifest_writer: &crate::manifest::ManifestWriter,
    kubo_url: &str,
    registry: &plugin::EntityRegistry,
) -> Result<String> {
    let kubo_url = kubo_url.to_string();
    // Snapshot the registry so we don't hold the registry lock while the
    // manifest writer serialises the shutdown read-modify-write.
    let snapshot: Vec<(String, Arc<plugin::EntityPlugin>)> = registry
        .read()
        .await
        .iter()
        .map(|(k, v)| (k.clone(), Arc::clone(v)))
        .collect();

    let (new_root_cid, ()) = manifest_writer
        .mutate_async(|manifest| {
            Box::pin(async move {
                // Persist each entity's state and lifecycle. Stateless entities
                // skip state saving but still get lifecycle: stopped.
                for (name, entity) in &snapshot {
                    // Stateless native entities are manifest markers/compiled-in runtime
                    // hooks. Stateful native entities still pass through prepare_reload_save(),
                    // whose native backend may currently be a no-op.
                    if entity.is_native() && entity.kind == PluginKind::Stateless {
                        continue;
                    }
                    let Some(entity_link) = manifest.entities.get(name).cloned() else {
                        tracing::warn!(name = %name, "{}", crate::i18n::t("bootstrap-entity-registry-not-in-manifest"));
                        continue;
                    };
                    let mut entity_node: EntityNode = match content::dag_get(&kubo_url, &entity_link.cid).await {
                        Ok(n) => n,
                        Err(e) => {
                            tracing::warn!(name = %name, error = %format!("{e:#}"), "{}", crate::i18n::t("bootstrap-entity-state-update-fetch-failed"));
                            continue;
                        }
                    };

                    if entity.kind != PluginKind::Stateless {
                        tracing::info!(name = %name, "{}", crate::i18n::t("entity-state-saving"));
                        match entity
                            .graceful_shutdown_save(&kubo_url, crate::plugin::graceful_shutdown_timeout())
                            .await
                        {
                            Ok(Some(cid)) => {
                                tracing::info!(name = %name, cid = %cid, "{}", crate::i18n::t("entity-state-saved"));
                                entity_node.state = Some(IpldLink::new(cid));
                            }
                            Ok(None) => {
                                tracing::info!(name = %name, "{}", crate::i18n::t("entity-state-empty"));
                            }
                            Err(e) => {
                                return Err(e).with_context(|| format!("saving state for entity '{name}'"));
                            }
                        }
                    }

                    match content::dag_put(&kubo_url, &entity_node).await {
                        Ok(new_cid) => {
                            tracing::info!(name = %name, cid = %new_cid, "{}", crate::i18n::t("bootstrap-entity-node-shutdown-updated"));
                            manifest
                                .entities
                                .insert(name.clone(), IpldLink::new(new_cid));
                        }
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("publishing updated entity node for '{name}'"));
                        }
                    }
                }
                Ok(())
            })
        })
        .await?;

    Ok(new_root_cid)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_kinds_overlay, apply_kinds_tree_overlay, default_remote_root_pin_name,
        owner_did_remote_pin_name, remote_pin_setup, remote_pin_target_named,
        runtime_did_remote_pin_name, runtime_did_remote_pin_target, runtime_remote_pin_target,
        BootstrapYaml,
    };
    use crate::entity::{EntityNode, Evaluator, IpldLink, KindNode, KindTree, RuntimeManifest};
    use ma_core::{check_cap, CAP_IDENTITY_PUBLISH, CAP_IPFS};
    use noyalib::compat::serde_yaml;
    use std::collections::{BTreeMap, HashMap};

    fn assert_daily_name(name: &str, base: &str) {
        let date = name
            .strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('-'))
            .expect("pin name is base + date");
        let mut parts = date.split('-');
        let year = parts.next().expect("pin name year");
        let month = parts.next().expect("pin name month");
        let day = parts.next().expect("pin name day");
        assert!(parts.next().is_none(), "pin name has one ISO date");
        assert_eq!(year.len(), 4);
        assert!(year.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(month.len(), 2);
        assert!(month.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(day.len(), 2);
        assert!(day.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn owner_did_remote_pin_name_uses_short_blake3_digest_of_ipns_and_utc_date() {
        let ipns = "k51qzi5uqu5dghqdt094m6nh2q31jabdwhew0838eezo8vjbys7wkzbcgvxawz";
        let did = format!("did:ma:{ipns}");
        let digest = blake3::hash(ipns.as_bytes()).to_hex();
        assert_daily_name(
            &owner_did_remote_pin_name(&did),
            &format!("ma-agent-{}", &digest[..16]),
        );
    }

    #[test]
    fn remote_pin_names_are_daily_and_distinct() {
        let root = default_remote_root_pin_name("sky");
        let did = runtime_did_remote_pin_name("sky");

        assert_daily_name(&root, "ma-runtime-sky-root");
        assert_daily_name(&did, "ma-runtime-sky-did");
        assert_ne!(root, did, "root and DID pins must not share a managed name");
    }

    #[test]
    fn configured_pin_name_applies_to_root_and_derives_the_did_name() {
        let file = temp_pin_file(
            "configured-name",
            "pin_remote: true\npin_remote_service: pinata\npin_remote_name: my-pins\npin_remote_overwrite: true\n",
        );
        let config = config_with_pin_file(&file);

        let root = runtime_remote_pin_target(&config).expect("root pin config");
        let did = runtime_did_remote_pin_target(&config).expect("DID pin config");

        assert_daily_name(&root.name, "my-pins");
        assert_daily_name(&did.name, "my-pins-did");
        let _ = std::fs::remove_file(file);
    }

    fn temp_pin_file(name: &str, contents: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("ma-runtime-{name}-{}.yaml", std::process::id()));
        std::fs::write(&path, contents).expect("write pin config file");
        path
    }

    fn config_with_pin_file(file: &std::path::Path) -> ma_core::Config {
        ma_core::Config::from_yaml_str(&format!("slug: sky\npin_remote_file: {}\n", file.display()))
            .expect("config")
    }

    fn pin_target(
        config: &ma_core::Config,
        name: &str,
        embedded: bool,
    ) -> Option<super::RemotePinTarget> {
        let setup = remote_pin_setup(config, embedded)?;
        Some(remote_pin_target_named(setup, name.to_string()))
    }

    #[test]
    fn embedded_remote_pin_reads_settings_from_pin_file() {
        let file = temp_pin_file(
            "embedded-pin",
            "pin_remote: true\npin_remote_service: pinata\npin_remote_api_url: https://pins.example/psa\npin_remote_api_secret: token\n",
        );
        let config = config_with_pin_file(&file);

        let target = pin_target(&config, "my-pins", true).expect("embedded pin target");

        assert_eq!(target.service.label(), "https://pins.example/psa");
        assert!(target.overwrite);
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn embedded_remote_pin_requires_api_credentials() {
        let file = temp_pin_file(
            "embedded-pin-no-secret",
            "pin_remote: true\npin_remote_api_url: https://pins.example/psa\n",
        );
        let config = config_with_pin_file(&file);

        assert!(pin_target(&config, "my-pins", true).is_none());
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn kubo_remote_pin_uses_settings_from_pin_file() {
        let file = temp_pin_file(
            "kubo-pin",
            "pin_remote: true\npin_remote_service: pinata\npin_remote_overwrite: false\n",
        );
        let config = config_with_pin_file(&file);

        let target = pin_target(&config, "my-pins", false).expect("kubo pin target");

        assert_eq!(target.service.label(), "pinata");
        assert!(!target.overwrite);
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn pin_settings_in_ma_yaml_are_ignored() {
        let file = temp_pin_file("ma-yaml-ignored", "pin_remote_service: pinata\n");
        let config = ma_core::Config::from_yaml_str(&format!(
            "slug: sky\npin_remote: true\npin_remote_service: pinata\npin_remote_name: my-pins\npin_overwrite: false\npin_remote_file: {}\n",
            file.display()
        ))
        .expect("config");

        assert!(runtime_remote_pin_target(&config).is_none());
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn relative_pin_remote_file_resolves_against_the_config_file() {
        let dir =
            std::env::temp_dir().join(format!("ma-runtime-pin-relative-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp config dir");
        std::fs::write(
            dir.join("pin.yaml"),
            "pin_remote: true\npin_remote_api_url: https://pins.example/psa\npin_remote_api_secret: token\n",
        )
        .expect("write pin config file");
        let mut config = ma_core::Config::from_yaml_str("slug: sky\npin_remote_file: pin.yaml\n")
            .expect("config");
        config.config_path = Some(dir.join("sky.yaml"));

        let target = pin_target(&config, "my-pins", true).expect("embedded pin target");

        assert_eq!(target.service.label(), "https://pins.example/psa");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_explicit_pin_remote_file_disables_remote_pinning() {
        let missing = std::env::temp_dir().join(format!(
            "ma-runtime-pin-missing-{}.yaml",
            std::process::id()
        ));
        let config = config_with_pin_file(&missing);

        assert!(pin_target(&config, "my-pins", true).is_none());
    }

    #[test]
    fn example_yaml_parses() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/bootstrap.example.yaml"
        ))
        .unwrap();
        let yaml: BootstrapYaml =
            serde_yaml::from_str(&raw).expect("bootstrap.example.yaml must parse");
        assert!(
            yaml.runtime.kinds.is_empty(),
            "runtime bootstrap example must not carry world-owned kind CIDs"
        );
        assert!(
            yaml.runtime.entities.is_empty(),
            "runtime bootstrap example must not carry world-owned entities"
        );
        assert!(
            yaml.runtime.grp.contains_key("owners"),
            "owners group must be present"
        );
        assert!(yaml.runtime.acls.contains_key("open"));
        assert!(yaml.runtime.acls.contains_key("owners"));
        assert!(yaml.runtime.acls.contains_key("scheduler"));

        let root_acl = yaml.runtime.acl.expect("root ACL must be present");
        assert!(check_cap(&root_acl, "did:ma:alice", CAP_IPFS).is_ok());
        assert!(check_cap(&root_acl, "did:ma:alice", CAP_IDENTITY_PUBLISH).is_ok());
    }

    #[tokio::test]
    async fn kinds_overlay_preserves_entities_and_entity_state() {
        let kubo = crate::testkubo::MockKubo::start().await;
        let old_kind = kind_node("/ma/test/0.0.1", "bafyoldbehaviour");
        let new_kind = kind_node("/ma/test/0.0.1", "bafynewbehaviour");
        let custom_kind = kind_node("/ma/custom/0.0.1", "bafycustombehaviour");
        let old_kind_cid = crate::content::dag_put(kubo.url(), &old_kind)
            .await
            .unwrap();
        let new_kind_cid = crate::content::dag_put(kubo.url(), &new_kind)
            .await
            .unwrap();
        let custom_kind_cid = crate::content::dag_put(kubo.url(), &custom_kind)
            .await
            .unwrap();
        let state_cid = kubo.add_bytes(b"persisted-state".to_vec()).await;
        let entity = EntityNode {
            kind: "/ma/test/0.0.1".to_string(),
            behaviour: None,
            acl: String::new(),
            state: Some(IpldLink::new(&state_cid)),
            parent: None,
            label: None,
            attributes: BTreeMap::new(),
            init: None,
            initialised: true,
            reload_error: None,
        };
        let entity_cid = crate::content::dag_put(kubo.url(), &entity).await.unwrap();
        let mut manifest = RuntimeManifest {
            acl: None,
            acls: HashMap::new(),
            protocol: "/ma/runtime/0.1.0".to_string(),
            kinds: KindTree::default(),
            entities: HashMap::from([("room".to_string(), IpldLink::new(&entity_cid))]),
            i18n: HashMap::new(),
            grp: HashMap::new(),
            config: BTreeMap::new(),
        };
        manifest
            .kinds
            .insert_protocol("/ma/test/0.0.1", IpldLink::new(&old_kind_cid));
        manifest
            .kinds
            .insert_protocol("/ma/custom/0.0.1", IpldLink::new(&custom_kind_cid));
        let root_cid = crate::content::dag_put(kubo.url(), &manifest)
            .await
            .unwrap();

        let mut overlay = KindTree::default();
        overlay.insert_protocol("/ma/test/0.0.1", IpldLink::new(&new_kind_cid));
        let kinds_cid = crate::content::dag_put(kubo.url(), &overlay).await.unwrap();

        let result = apply_kinds_overlay(&root_cid, &kinds_cid, kubo.url())
            .await
            .unwrap();
        assert_eq!(result.changed_protocols, vec!["/ma/test/0.0.1"]);

        let updated: RuntimeManifest = crate::content::dag_get(kubo.url(), &result.root_cid)
            .await
            .unwrap();
        assert_eq!(
            updated.entities.get("room").map(|link| link.cid.as_str()),
            Some(entity_cid.as_str())
        );
        assert_eq!(
            updated
                .kinds
                .get_protocol("/ma/test/0.0.1")
                .map(|link| link.cid.as_str()),
            Some(new_kind_cid.as_str())
        );
        assert_eq!(
            updated
                .kinds
                .get_protocol("/ma/custom/0.0.1")
                .map(|link| link.cid.as_str()),
            Some(custom_kind_cid.as_str())
        );
        let entity_after: EntityNode = crate::content::dag_get(kubo.url(), &entity_cid)
            .await
            .unwrap();
        assert_eq!(
            entity_after.state.map(|link| link.cid),
            Some(state_cid),
            "overlay must not rewrite entity state"
        );
    }

    #[tokio::test]
    async fn kinds_overlay_resolves_base_added_in_same_tree() {
        let kubo = crate::testkubo::MockKubo::start().await;
        let node = kind_node("/ma/node/0.0.1", "bafynodebehaviour");
        let mut avatar = kind_node("/ma/avatar/0.0.1", "bafyavatarbehaviour");
        avatar.extends = Some("/ma/node/0.0.1".to_string());
        let node_cid = crate::content::dag_put(kubo.url(), &node).await.unwrap();
        let avatar_cid = crate::content::dag_put(kubo.url(), &avatar).await.unwrap();

        let mut overlay = KindTree::default();
        overlay.insert_protocol("/ma/avatar/0.0.1", IpldLink::new(&avatar_cid));
        overlay.insert_protocol("/ma/node/0.0.1", IpldLink::new(&node_cid));
        let mut manifest = RuntimeManifest::default();

        let changed = apply_kinds_tree_overlay(&mut manifest, &overlay, kubo.url())
            .await
            .unwrap();

        assert_eq!(changed, vec!["/ma/avatar/0.0.1", "/ma/node/0.0.1"]);
        assert!(manifest.kinds.get_protocol("/ma/avatar/0.0.1").is_some());
        assert!(manifest.kinds.get_protocol("/ma/node/0.0.1").is_some());
    }

    fn kind_node(protocol: &str, behaviour_cid: &str) -> KindNode {
        KindNode {
            protocol: protocol.to_string(),
            cid: None,
            kind_type: Evaluator::Extism,
            behaviour: Some(IpldLink::new(behaviour_cid)),
            behaviour_chain: Vec::new(),
            host_functions: Vec::new(),
            attributes: BTreeMap::new(),
            extends: None,
        }
    }
}
