//! In-process mock of an IPFS Pinning Service API (PSA) endpoint for tests.
//!
//! Implements the subset the runtime uses: `GET /pins` (with `status`, `name`,
//! `limit` and `before` filters), `POST /pins` and `DELETE /pins/{requestid}`,
//! all behind a bearer token. Enough to drive the embedded backend's remote-pin
//! reconciliation without a real pinning service.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{
    extract::{Path, RawQuery, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::testkubo::query_arg;

#[derive(Clone)]
struct PinRecord {
    requestid: String,
    created: String,
    cid: String,
    name: String,
    status: &'static str,
}

#[derive(Clone)]
struct MockState {
    pins: Arc<Mutex<Vec<PinRecord>>>,
    next_seq: Arc<AtomicU32>,
    adds: Arc<AtomicUsize>,
    page_size: Arc<AtomicUsize>,
    lag_adds: Arc<AtomicBool>,
    duplicate_adds: Arc<AtomicBool>,
    token: Arc<String>,
}

/// A running in-process mock pinning service. Pass [`Self::url`] as the
/// service's PSA endpoint and [`Self::token`] as its bearer token.
pub struct MockPinningService {
    url: String,
    state: MockState,
}

impl MockPinningService {
    /// Bind an ephemeral port and start serving the PSA endpoints.
    pub async fn start(token: &str) -> Self {
        let state = MockState {
            pins: Arc::new(Mutex::new(Vec::new())),
            next_seq: Arc::new(AtomicU32::new(0)),
            adds: Arc::new(AtomicUsize::new(0)),
            page_size: Arc::new(AtomicUsize::new(1000)),
            lag_adds: Arc::new(AtomicBool::new(false)),
            duplicate_adds: Arc::new(AtomicBool::new(false)),
            token: Arc::new(token.to_string()),
        };
        let app = Router::new()
            .route("/pins", get(list_pins).post(add_pin))
            .route("/pins/{requestid}", delete(remove_pin))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url: format!("http://{addr}"),
            state,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.state.token
    }

    /// Seed a pin record as a pinning service would report it.
    pub async fn add_pin(&self, name: &str, cid: &str) {
        let record = next_record(&self.state, name, cid);
        self.state.pins.lock().await.push(record);
    }

    /// CIDs currently recorded under the exact `name`, newest first.
    pub async fn pins_named(&self, name: &str) -> Vec<String> {
        let pins = self.state.pins.lock().await;
        let mut matching: Vec<&PinRecord> = pins.iter().filter(|pin| pin.name == name).collect();
        matching.sort_by(|a, b| b.created.cmp(&a.created));
        let cids: Vec<String> = matching.iter().map(|pin| pin.cid.clone()).collect();
        drop(pins);
        cids
    }

    /// Number of `POST /pins` requests served so far.
    pub fn add_count(&self) -> usize {
        self.state.adds.load(Ordering::SeqCst)
    }

    /// Cap the number of results `GET /pins` returns per page, forcing
    /// pagination even when the client asks for the spec maximum.
    pub fn set_page_size(&self, size: usize) {
        self.state.page_size.store(size, Ordering::SeqCst);
    }

    /// Accept `POST /pins` without listing the new pin, like a service that has
    /// not processed the request yet.
    pub fn lag_adds(&self) {
        self.state.lag_adds.store(true, Ordering::SeqCst);
    }

    /// Answer `POST /pins` with a duplicate-object failure.
    pub fn reply_duplicate_on_add(&self) {
        self.state.duplicate_adds.store(true, Ordering::SeqCst);
    }
}

fn next_record(state: &MockState, name: &str, cid: &str) -> PinRecord {
    let seq = state.next_seq.fetch_add(1, Ordering::SeqCst);
    PinRecord {
        requestid: format!("req-{seq}"),
        created: format!(
            "2026-01-01T{:02}:{:02}:{:02}Z",
            (seq / 3600) % 24,
            (seq / 60) % 60,
            seq % 60
        ),
        cid: cid.to_string(),
        name: name.to_string(),
        status: "queued",
    }
}

fn pin_status_json(record: &PinRecord) -> Value {
    json!({
        "requestid": record.requestid,
        "status": record.status,
        "created": record.created,
        "pin": { "cid": record.cid, "name": record.name },
        "delegates": [],
    })
}

fn authorised(state: &MockState, headers: &HeaderMap) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {}", state.token.as_str()))
}

fn failure(status: StatusCode, reason: &str, details: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "reason": reason, "details": details } })),
    )
        .into_response()
}

async fn list_pins(
    State(state): State<MockState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    if !authorised(&state, &headers) {
        return failure(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "invalid access token",
        );
    }
    let statuses: Vec<String> = query_arg(raw.as_deref(), "status").map_or_else(
        || vec!["pinned".to_string()],
        |raw| raw.split(',').map(str::to_string).collect(),
    );
    let name = query_arg(raw.as_deref(), "name");
    let before = query_arg(raw.as_deref(), "before");
    let limit = query_arg(raw.as_deref(), "limit")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(10);

    let pins = state.pins.lock().await;
    let mut matching: Vec<&PinRecord> = pins
        .iter()
        .filter(|pin| statuses.iter().any(|status| status.as_str() == pin.status))
        .filter(|pin| name.as_ref().is_none_or(|wanted| &pin.name == wanted))
        .filter(|pin| before.as_ref().is_none_or(|cut| &pin.created < cut))
        .collect();
    matching.sort_by(|a, b| b.created.cmp(&a.created));
    let count = matching.len();
    let page_size = limit.min(state.page_size.load(Ordering::SeqCst)).max(1);
    let results: Vec<Value> = matching
        .into_iter()
        .take(page_size)
        .map(pin_status_json)
        .collect();
    drop(pins);
    Json(json!({ "count": count, "results": results })).into_response()
}

async fn add_pin(
    State(state): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorised(&state, &headers) {
        return failure(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "invalid access token",
        );
    }
    let cid = body
        .get("cid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    state.adds.fetch_add(1, Ordering::SeqCst);
    if state.duplicate_adds.load(Ordering::SeqCst) {
        return failure(StatusCode::CONFLICT, "DUPLICATE_OBJECT", "already pinned");
    }
    let record = next_record(&state, &name, &cid);
    if !state.lag_adds.load(Ordering::SeqCst) {
        state.pins.lock().await.push(record.clone());
    }
    (StatusCode::ACCEPTED, Json(pin_status_json(&record))).into_response()
}

async fn remove_pin(
    State(state): State<MockState>,
    headers: HeaderMap,
    Path(requestid): Path<String>,
) -> Response {
    if !authorised(&state, &headers) {
        return failure(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "invalid access token",
        );
    }
    let mut pins = state.pins.lock().await;
    let before = pins.len();
    pins.retain(|pin| pin.requestid != requestid);
    let removed = pins.len() != before;
    drop(pins);
    if removed {
        StatusCode::ACCEPTED.into_response()
    } else {
        failure(StatusCode::NOT_FOUND, "NOT_FOUND", "no such pin")
    }
}
