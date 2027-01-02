//! Remote pinning services.
//!
//! The `kubo` backend delegates remote pinning to a service registered in Kubo
//! (`pin/remote/*`). The `embedded` backend has no Kubo to hold that
//! registration, so it talks to the service itself using the IPFS Pinning
//! Service API (PSA): `GET /pins`, `POST /pins` and `DELETE /pins/{requestid}`
//! with a bearer token (<https://ipfs.github.io/pinning-services-api-spec/>).
//!
//! Both transports share the reconcile policy below: keep exactly one managed
//! pin per dated name, sweep stale records belonging to that managed name only
//! after the fresh CID is confirmed on the service, and never touch sibling
//! managed pins or earlier days' backups.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use noyalib::compat::serde_yaml;
use serde::Deserialize;

/// One remote-pin record as reported by the pinning backend.
#[derive(Debug, Clone)]
pub struct RemotePin {
    pub name: String,
    pub cid: String,
    /// Opaque removal handle (the PSA `requestid`). Kubo removes by cid + name
    /// filters instead and leaves this `None`.
    pub request_id: Option<String>,
}

/// The shared remote pinning configuration, read from `pin.yaml`.
///
/// The file is shared by every runtime on a machine, so every remote pinning
/// setting lives here instead of in the per-instance `ma.yaml`; only the
/// optional `pin_remote_file` path stays in `ma.yaml`. Every key carries the
/// `pin_remote_` namespace it would have in `ma.yaml`, so the file is a clean
/// lift-out of those keys rather than a second naming scheme: remote pinning
/// is a distinct concern from any future local pinning settings. The `embedded`
/// backend needs `pin_remote_api_url` and `pin_remote_api_secret`; the `kubo`
/// backend needs `pin_remote_service`, the name of a service registered in
/// Kubo. `pin_remote` enables remote pinning (default `false`) and
/// `pin_remote_overwrite` defaults to `true`. When `pin_remote_name` is unset
/// the managed pin names derive from the runtime slug, so several instances can
/// share one service file. Unknown keys are rejected.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
// Every field name mirrors its `pin_remote_`-prefixed YAML key verbatim.
#[allow(clippy::struct_field_names)]
pub struct PinSettings {
    #[serde(default)]
    pub pin_remote: Option<bool>,
    #[serde(default)]
    pub pin_remote_service: Option<String>,
    #[serde(default)]
    pub pin_remote_api_url: Option<String>,
    #[serde(default)]
    pub pin_remote_api_secret: Option<String>,
    #[serde(default)]
    pub pin_remote_name: Option<String>,
    #[serde(default)]
    pub pin_remote_overwrite: Option<bool>,
}

fn trimmed_opt(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl PinSettings {
    /// Read and parse `path`. Returns `Ok(None)` when the file does not exist.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let raw: Self =
            serde_yaml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
        Ok(Some(Self {
            pin_remote_service: trimmed_opt(raw.pin_remote_service),
            pin_remote_api_url: trimmed_opt(raw.pin_remote_api_url),
            pin_remote_api_secret: trimmed_opt(raw.pin_remote_api_secret),
            pin_remote_name: trimmed_opt(raw.pin_remote_name),
            ..raw
        }))
    }

    /// Whether remote pinning is enabled (`pin_remote`, default `false`).
    pub fn is_enabled(&self) -> bool {
        self.pin_remote.unwrap_or(false)
    }

    /// Whether stale records under the managed name are removed
    /// (`pin_remote_overwrite`, default `true`).
    pub fn overwrite(&self) -> bool {
        self.pin_remote_overwrite.unwrap_or(true)
    }
}

/// The pinning service a remote pin is mirrored to.
#[derive(Clone)]
pub enum RemotePinService {
    /// A pinning service registered in Kubo and addressed by its service name.
    Kubo { kubo_url: String, service: String },
    /// A Pinning Service API endpoint addressed directly with a bearer token.
    PinningApi { api_url: String, token: String },
}

impl RemotePinService {
    /// Human-readable target for log lines. Never includes credentials.
    pub fn label(&self) -> &str {
        match self {
            Self::Kubo { service, .. } => service,
            Self::PinningApi { api_url, .. } => api_url,
        }
    }

    async fn list(&self) -> Result<Vec<RemotePin>> {
        match self {
            Self::Kubo { kubo_url, service } => {
                crate::kubo::list_remote_pins(kubo_url, service).await
            }
            Self::PinningApi { api_url, token } => psa_list(api_url, token).await,
        }
    }

    async fn add(&self, name: &str, cid: &str) -> Result<()> {
        match self {
            Self::Kubo { kubo_url, service } => {
                crate::kubo::add_remote_pin(kubo_url, service, name, cid).await
            }
            Self::PinningApi { api_url, token } => psa_add(api_url, token, name, cid).await,
        }
    }

    async fn remove(&self, pin: &RemotePin) -> Result<()> {
        match self {
            Self::Kubo { kubo_url, service } => {
                crate::kubo::remove_remote_pin(kubo_url, service, pin).await
            }
            Self::PinningApi { api_url, token } => psa_remove(api_url, token, pin).await,
        }
    }
}

/// How many times to re-list after an add before concluding the service has
/// not surfaced the fresh pin yet.
const REMOTE_PIN_CONFIRM_ATTEMPTS: usize = 3;
const REMOTE_PIN_CONFIRM_DELAY: Duration = Duration::from_secs(1);

/// The undated base of a dated managed name, e.g. `ma-runtime-sky-root` for
/// `ma-runtime-sky-root-2026-11-03`. Also strips ma-core's `~new` suffix.
fn dated_base(name: &str) -> Option<&str> {
    let name = name.strip_suffix("~new").unwrap_or(name);
    let (base, day) = name.rsplit_once('-')?;
    let (base, month) = base.rsplit_once('-')?;
    let (base, year) = base.rsplit_once('-')?;
    [year, month, day]
        .iter()
        .zip([4, 2, 2])
        .all(|(part, len)| part.len() == len && part.chars().all(|c| c.is_ascii_digit()))
        .then_some(base)
}

/// Whether `pin` belongs to the managed pin named `name`.
///
/// `undated` is the same pin's base name: builds before the daily naming scheme
/// was restored wrote undated records, and those are cleaned up here. Other
/// dates are deliberately not included — they are previous days' backups.
fn belongs_to_managed_pin(
    name: &str,
    in_flight: &str,
    undated: Option<&str>,
    pin: &RemotePin,
) -> bool {
    if pin.name == name || pin.name == in_flight {
        return true;
    }
    undated.is_some_and(|base| pin.name == base || pin.name.strip_suffix("~new") == Some(base))
}

/// Re-list after an add until the fresh record is visible.
///
/// Even a synchronous add can be reported by the service slightly after the
/// request returns, so the reconcile confirms the record before it removes
/// anything.
async fn confirm_remote_pin(
    service: &RemotePinService,
    name: &str,
    cid: &str,
) -> Result<Vec<RemotePin>> {
    let mut pins = service.list().await?;
    for _ in 1..REMOTE_PIN_CONFIRM_ATTEMPTS {
        if pins.iter().any(|pin| pin.name == name && pin.cid == cid) {
            break;
        }
        tokio::time::sleep(REMOTE_PIN_CONFIRM_DELAY).await;
        pins = service.list().await?;
    }
    Ok(pins)
}

/// Ensure `cid` is pinned under the managed `name` and, when `overwrite` is
/// set, remove every other record belonging to that managed pin.
///
/// Managed names carry today's UTC date. Within that name, `name` and ma-core's
/// in-flight `<name>~new` are reconciled to the fresh CID; records under other
/// dates are left alone because they are earlier daily backups. Undated records
/// written by builds before the daily scheme was restored are removed too.
/// Removal is always scoped to the record's own name, so a sibling managed pin
/// (root, DID, owner document) that happens to hold the same CID is preserved.
///
/// Nothing is removed until the fresh CID is confirmed on the service. A
/// background pin request can be accepted long before it is listed, and
/// deleting the previous record first would leave the managed pin missing. If
/// the fresh CID never surfaces, any existing record that already holds it is
/// kept and stale cleanup is skipped for this pass.
///
/// The reconcile runs inline rather than as a detached ma-core job: a runtime
/// that restarts before the background task finishes would otherwise add one
/// pin per start and never remove the previous one. The pin is only added when
/// the managed name does not already hold `cid`, which avoids the
/// duplicate-object churn on every restart and republication.
pub async fn replace_named_remote_pin(
    service: &RemotePinService,
    name: &str,
    cid: &str,
    overwrite: bool,
) -> Result<usize> {
    let pins = service.list().await?;
    let pins = if pins.iter().any(|pin| pin.name == name && pin.cid == cid) {
        pins
    } else {
        service.add(name, cid).await?;
        confirm_remote_pin(service, name, cid).await?
    };
    if !overwrite {
        return Ok(0);
    }

    let in_flight = ma_core::in_flight_pin_name(name);
    let undated = dated_base(name);
    let keep = pins
        .iter()
        .find(|pin| pin.name == name && pin.cid == cid)
        // The service may not have surfaced the fresh record yet; an existing
        // record that already holds this CID is still safe to keep.
        .or_else(|| {
            pins.iter().find(|pin| {
                pin.cid == cid && belongs_to_managed_pin(name, &in_flight, undated, pin)
            })
        });
    let Some(keep) = keep else {
        tracing::warn!(
            name = %name,
            service = service.label(),
            cid = %cid,
            "fresh remote pin is not visible yet; keeping existing pins"
        );
        return Ok(0);
    };

    let mut removed = 0;
    for pin in &pins {
        if !belongs_to_managed_pin(name, &in_flight, undated, pin) {
            continue;
        }
        if pin.name == keep.name && pin.cid == keep.cid {
            continue;
        }
        service.remove(pin).await?;
        removed += 1;
    }
    Ok(removed)
}

// ── IPFS Pinning Service API (PSA) ───────────────────────────────────────────

/// Pin states worth listing. Without a `status` filter the spec returns only
/// `pinned`, so queued, in-flight and failed requests must be requested too.
const PSA_STATUS_FILTER: &str = "queued,pinning,pinned,failed";
/// Spec maximum page size; `count` in the response tells us whether pages
/// remain.
const PSA_PAGE_LIMIT: u32 = 1000;
/// Safety bound on pagination rounds for a misbehaving service.
const PSA_MAX_PAGES: usize = 100;

#[derive(Deserialize)]
struct PsaPinResults {
    count: usize,
    results: Vec<PsaPinStatus>,
}

#[derive(Deserialize)]
struct PsaPinStatus {
    requestid: String,
    #[serde(default)]
    created: String,
    pin: PsaPin,
}

#[derive(Deserialize)]
struct PsaPin {
    cid: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct PsaFailure {
    error: PsaFailureDetail,
}

#[derive(Deserialize)]
struct PsaFailureDetail {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    details: String,
}

fn psa_error(op: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    match serde_json::from_str::<PsaFailure>(body) {
        Ok(failure) if !failure.error.reason.is_empty() => anyhow!(
            "{op} failed with HTTP {status}: {} {}",
            failure.error.reason,
            failure.error.details
        ),
        _ => anyhow!("{op} failed with HTTP {status}: {body}"),
    }
}

/// List every pin on the service, paging with `before` until the service
/// reports no further results.
async fn psa_list(api_url: &str, token: &str) -> Result<Vec<RemotePin>> {
    let url = format!("{}/pins", api_url.trim_end_matches('/'));
    let limit = PSA_PAGE_LIMIT.to_string();
    let mut pins = Vec::new();
    let mut before: Option<String> = None;
    for _ in 0..PSA_MAX_PAGES {
        let mut query: Vec<(&str, &str)> = vec![("status", PSA_STATUS_FILTER), ("limit", &limit)];
        if let Some(before) = before.as_deref() {
            query.push(("before", before));
        }
        let response = crate::kubo::client()
            .get(&url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/json")
            .query(&query)
            .send()
            .await
            .with_context(|| format!("listing remote pins at {url}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(psa_error("GET /pins", status, &body));
        }
        let page: PsaPinResults = serde_json::from_str(&body)
            .map_err(|error| anyhow!("failed parsing GET /pins response: {error} body={body}"))?;
        let page_len = page.results.len();
        let oldest_created = page.results.last().map(|entry| entry.created.clone());
        pins.extend(page.results.into_iter().map(|entry| RemotePin {
            name: entry.pin.name.unwrap_or_default(),
            cid: entry.pin.cid,
            request_id: Some(entry.requestid),
        }));
        if page_len == 0 || page_len >= page.count {
            break;
        }
        let Some(oldest_created) = oldest_created.filter(|created| !created.is_empty()) else {
            break;
        };
        if before.as_deref() == Some(oldest_created.as_str()) {
            break;
        }
        before = Some(oldest_created);
    }
    Ok(pins)
}

/// Request a recursive pin under `name`. A service that reports the object as
/// already pinned is treated as success, matching the Kubo path.
async fn psa_add(api_url: &str, token: &str, name: &str, cid: &str) -> Result<()> {
    let url = format!("{}/pins", api_url.trim_end_matches('/'));
    let response = crate::kubo::client()
        .post(&url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&serde_json::json!({ "cid": cid, "name": name }))
        .send()
        .await
        .with_context(|| format!("adding remote pin {cid} at {url}"))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    let lower = body.to_ascii_lowercase();
    if lower.contains("already") || lower.contains("duplicate") {
        return Ok(());
    }
    Err(psa_error("POST /pins", status, &body))
}

/// Remove exactly one pin record by its `requestid`. A record the service no
/// longer knows is treated as already removed.
async fn psa_remove(api_url: &str, token: &str, pin: &RemotePin) -> Result<()> {
    let Some(request_id) = pin.request_id.as_deref() else {
        bail!(
            "cannot remove remote pin {} ({}) without a requestid",
            pin.cid,
            pin.name
        );
    };
    let mut url = reqwest::Url::parse(&format!("{}/pins/", api_url.trim_end_matches('/')))
        .with_context(|| format!("invalid pinning service API URL {api_url:?}"))?;
    url.path_segments_mut()
        .map_err(|()| anyhow!("pinning service API URL {api_url:?} cannot carry a path"))?
        .pop_if_empty()
        .push(request_id);
    let response = crate::kubo::client()
        .delete(url)
        .bearer_auth(token)
        .send()
        .await
        .with_context(|| format!("removing remote pin {request_id}"))?;
    let status = response.status();
    if status.is_success() || status.as_u16() == 404 {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    Err(psa_error("DELETE /pins/{requestid}", status, &body))
}

#[cfg(test)]
mod tests {
    use super::{replace_named_remote_pin, PinSettings, RemotePinService};
    use crate::testkubo::MockKubo;
    use crate::testpinning::MockPinningService;
    use noyalib::compat::serde_yaml;

    #[test]
    fn example_pin_service_file_parses() {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/pin.example.yaml"))
            .unwrap();
        let file: PinSettings = serde_yaml::from_str(&raw).expect("pin.example.yaml must parse");
        assert!(file.is_enabled());
        assert_eq!(file.pin_remote_service.as_deref(), Some("pinata"));
        assert!(file.pin_remote_api_url.is_some());
        assert!(file.pin_remote_api_secret.is_some());
        assert!(file.overwrite());
    }

    #[test]
    fn keys_outside_the_pin_remote_namespace_are_rejected() {
        for raw in [
            "pin_remote: true\nservice: pinata\n",
            "pin_remote: true\npin_api_url: https://pins.example/psa\n",
            "pin_remote: true\npin_overwrite: false\n",
        ] {
            serde_yaml::from_str::<PinSettings>(raw)
                .expect_err("pin.yaml keys must carry the pin_remote_ namespace");
        }
    }

    fn kubo_service(kubo: &MockKubo, service: &str) -> RemotePinService {
        RemotePinService::Kubo {
            kubo_url: kubo.url().to_string(),
            service: service.to_string(),
        }
    }

    fn pinning_api(pins: &MockPinningService) -> RemotePinService {
        RemotePinService::PinningApi {
            api_url: pins.url().to_string(),
            token: pins.token().to_string(),
        }
    }

    #[tokio::test]
    async fn replace_named_remote_pin_removes_stale_and_in_flight_pins() {
        let kubo = MockKubo::start().await;
        let name = "ma-runtime-sky-root-2026-11-03";
        let in_flight = ma_core::in_flight_pin_name(name);
        kubo.add_remote_pin("pinata", name, "bafyold").await;
        kubo.add_remote_pin("pinata", &in_flight, "bafyinflight")
            .await;

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, "pinata"), name, "bafynew", true)
                .await
                .unwrap();

        assert_eq!(removed, 2);
        assert_eq!(kubo.remote_pins_named("pinata", name).await, ["bafynew"]);
        assert_eq!(
            kubo.remote_pins_named("pinata", &in_flight).await,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn replace_named_remote_pin_without_overwrite_keeps_stale_pins() {
        let kubo = MockKubo::start().await;
        let name = "ma-runtime-sky-root-2026-11-03";
        kubo.add_remote_pin("pinata", name, "bafyold").await;

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, "pinata"), name, "bafynew", false)
                .await
                .unwrap();

        assert_eq!(removed, 0);
        let mut pins = kubo.remote_pins_named("pinata", name).await;
        pins.sort();
        assert_eq!(pins, ["bafynew", "bafyold"]);
    }

    #[tokio::test]
    async fn replace_named_remote_pin_keeps_sibling_names() {
        let kubo = MockKubo::start().await;
        let service = "pinata-sibling";
        let root = "ma-runtime-sky-root-2026-11-03";
        let did = "ma-runtime-sky-did-2026-11-03";
        // Both managed names legitimately hold the same document-ish CID. A
        // CID-only removal would delete the DID pin along with the root pin.
        kubo.add_remote_pin(service, root, "bafyshared").await;
        kubo.add_remote_pin(service, did, "bafyshared").await;

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, service), root, "bafynew", true)
                .await
                .unwrap();

        assert_eq!(removed, 1);
        assert_eq!(kubo.remote_pins_named(service, root).await, ["bafynew"]);
        assert_eq!(kubo.remote_pins_named(service, did).await, ["bafyshared"]);
    }

    #[tokio::test]
    async fn replace_named_remote_pin_keeps_previous_days() {
        let kubo = MockKubo::start().await;
        let service = "pinata-days";
        let current = "ma-runtime-sky-root-2026-11-03";
        let previous = "ma-runtime-sky-root-2026-11-02";
        kubo.add_remote_pin(service, previous, "bafyday1").await;
        kubo.add_remote_pin(service, current, "bafyold").await;

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, service), current, "bafynew", true)
                .await
                .unwrap();

        assert_eq!(removed, 1);
        assert_eq!(kubo.remote_pins_named(service, current).await, ["bafynew"]);
        assert_eq!(
            kubo.remote_pins_named(service, previous).await,
            ["bafyday1"],
            "earlier days are backups and must survive"
        );
    }

    #[tokio::test]
    async fn replace_named_remote_pin_removes_undated_artifacts() {
        let kubo = MockKubo::start().await;
        let service = "pinata-undated";
        let undated = "ma-runtime-joanna-root";
        let undated_in_flight = ma_core::in_flight_pin_name(undated);
        let current = "ma-runtime-joanna-root-2026-11-03";
        kubo.add_remote_pin(service, undated, "bafyundated").await;
        kubo.add_remote_pin(service, &undated_in_flight, "bafyundated2")
            .await;

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, service), current, "bafynew", true)
                .await
                .unwrap();

        assert_eq!(removed, 2);
        assert_eq!(
            kubo.remote_pins_named(service, undated).await,
            Vec::<String>::new()
        );
        assert_eq!(
            kubo.remote_pins_named(service, &undated_in_flight).await,
            Vec::<String>::new()
        );
        assert_eq!(kubo.remote_pins_named(service, current).await, ["bafynew"]);
    }

    #[tokio::test]
    async fn replace_named_remote_pin_keeps_existing_pin_when_fresh_is_not_visible() {
        let kubo = MockKubo::start().await;
        let service = "pinata-lag";
        let name = "ma-runtime-joanna-root-2026-11-03";
        kubo.add_remote_pin(service, name, "bafyold").await;
        kubo.lag_remote_adds();

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, service), name, "bafynew", true)
                .await
                .unwrap();

        // The fresh pin never surfaced, so the previous managed pin must stay.
        assert_eq!(removed, 0);
        assert_eq!(kubo.remote_pins_named(service, name).await, ["bafyold"]);
    }

    #[tokio::test]
    async fn replace_named_remote_pin_keeps_undated_record_holding_the_fresh_cid() {
        let kubo = MockKubo::start().await;
        let service = "pinata-lag-undated";
        let undated = "ma-runtime-joanna-root";
        let undated_in_flight = ma_core::in_flight_pin_name(undated);
        let name = "ma-runtime-joanna-root-2026-11-03";
        kubo.add_remote_pin(service, undated, "bafynew").await;
        kubo.add_remote_pin(service, &undated_in_flight, "bafyold")
            .await;
        kubo.lag_remote_adds();

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, service), name, "bafynew", true)
                .await
                .unwrap();

        // The undated record holding the fresh CID is the fallback; the stale
        // in-flight record goes.
        assert_eq!(removed, 1);
        assert_eq!(kubo.remote_pins_named(service, undated).await, ["bafynew"]);
        assert_eq!(
            kubo.remote_pins_named(service, &undated_in_flight).await,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn replace_named_remote_pin_does_not_readd_live_cid() {
        let kubo = MockKubo::start().await;
        let service = "pinata-count";
        let name = "ma-runtime-sky-did-2026-11-03";
        kubo.add_remote_pin(service, name, "bafylive").await;

        let removed =
            replace_named_remote_pin(&kubo_service(&kubo, service), name, "bafylive", true)
                .await
                .unwrap();

        assert_eq!(removed, 0);
        assert_eq!(kubo.remote_add_count(), 0);
        assert_eq!(kubo.remote_pins_named(service, name).await, ["bafylive"]);
    }

    // ── Pinning Service API ──────────────────────────────────────────────────

    #[tokio::test]
    async fn pinning_api_replaces_stale_and_in_flight_pins() {
        let pins = MockPinningService::start("secret-token").await;
        let name = "ma-runtime-sky-root-2026-11-03";
        let in_flight = ma_core::in_flight_pin_name(name);
        pins.add_pin(name, "bafyold").await;
        pins.add_pin(&in_flight, "bafyinflight").await;

        let removed = replace_named_remote_pin(&pinning_api(&pins), name, "bafynew", true)
            .await
            .unwrap();

        assert_eq!(removed, 2);
        assert_eq!(pins.pins_named(name).await, ["bafynew"]);
        assert_eq!(pins.pins_named(&in_flight).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn pinning_api_keeps_sibling_and_previous_day_pins() {
        let pins = MockPinningService::start("secret-token").await;
        let root = "ma-runtime-sky-root-2026-11-03";
        let did = "ma-runtime-sky-did-2026-11-03";
        let previous = "ma-runtime-sky-root-2026-11-02";
        pins.add_pin(root, "bafyshared").await;
        pins.add_pin(did, "bafyshared").await;
        pins.add_pin(previous, "bafyday1").await;

        let removed = replace_named_remote_pin(&pinning_api(&pins), root, "bafynew", true)
            .await
            .unwrap();

        assert_eq!(removed, 1);
        assert_eq!(pins.pins_named(root).await, ["bafynew"]);
        assert_eq!(pins.pins_named(did).await, ["bafyshared"]);
        assert_eq!(pins.pins_named(previous).await, ["bafyday1"]);
    }

    #[tokio::test]
    async fn pinning_api_paginates_through_every_record() {
        let pins = MockPinningService::start("secret-token").await;
        pins.set_page_size(2);
        let name = "ma-runtime-sky-root-2026-11-03";
        let in_flight = ma_core::in_flight_pin_name(name);
        // Filler pins push the stale records onto later pages.
        pins.add_pin("other-a", "bafyfiller-a").await;
        pins.add_pin(name, "bafyold").await;
        pins.add_pin("other-b", "bafyfiller-b").await;
        pins.add_pin(&in_flight, "bafyinflight").await;
        pins.add_pin("other-c", "bafyfiller-c").await;

        let removed = replace_named_remote_pin(&pinning_api(&pins), name, "bafynew", true)
            .await
            .unwrap();

        assert_eq!(removed, 2);
        assert_eq!(pins.pins_named(name).await, ["bafynew"]);
        assert_eq!(pins.pins_named(&in_flight).await, Vec::<String>::new());
        assert_eq!(pins.pins_named("other-a").await, ["bafyfiller-a"]);
    }

    #[tokio::test]
    async fn pinning_api_keeps_existing_pin_when_fresh_is_not_visible() {
        let pins = MockPinningService::start("secret-token").await;
        let name = "ma-runtime-joanna-root-2026-11-03";
        pins.add_pin(name, "bafyold").await;
        pins.lag_adds();

        let removed = replace_named_remote_pin(&pinning_api(&pins), name, "bafynew", true)
            .await
            .unwrap();

        assert_eq!(removed, 0);
        assert_eq!(pins.pins_named(name).await, ["bafyold"]);
    }

    #[tokio::test]
    async fn pinning_api_does_not_readd_live_cid() {
        let pins = MockPinningService::start("secret-token").await;
        let name = "ma-runtime-sky-did-2026-11-03";
        pins.add_pin(name, "bafylive").await;

        let removed = replace_named_remote_pin(&pinning_api(&pins), name, "bafylive", true)
            .await
            .unwrap();

        assert_eq!(removed, 0);
        assert_eq!(pins.add_count(), 0);
        assert_eq!(pins.pins_named(name).await, ["bafylive"]);
    }

    #[tokio::test]
    async fn pinning_api_rejects_an_invalid_token() {
        let pins = MockPinningService::start("secret-token").await;
        let name = "ma-runtime-sky-root-2026-11-03";
        let service = RemotePinService::PinningApi {
            api_url: pins.url().to_string(),
            token: "wrong-token".to_string(),
        };

        let error = replace_named_remote_pin(&service, name, "bafynew", true)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("401"),
            "expected an HTTP 401 error, got: {error}"
        );
        assert_eq!(pins.add_count(), 0);
    }

    #[tokio::test]
    async fn pinning_api_accepts_an_already_pinned_reply() {
        let pins = MockPinningService::start("secret-token").await;
        let name = "ma-runtime-sky-root-2026-11-03";
        pins.reply_duplicate_on_add();

        let removed = replace_named_remote_pin(&pinning_api(&pins), name, "bafynew", true)
            .await
            .unwrap();

        // The service refused the duplicate and did not list the pin, so no
        // record is removed; the add itself must still count as success.
        assert_eq!(removed, 0);
    }
}
