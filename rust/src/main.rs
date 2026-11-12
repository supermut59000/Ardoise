//! Ardoise server — Rust port of backend/ (FastAPI + MariaDB -> axum + SQLite).
//! Same wire contract (camelCase), same error shapes ({"detail": "..."}),
//! same semantics: append-only op log, idempotent push, pull by cursor.

mod db;
mod pushmod;
mod rate;
mod wire;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use db::Db;
use futures_util::{Stream, StreamExt};
use pushmod::Config as PushConfig;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tower_http::cors::{Any, CorsLayer};
use wire::{
    GroupOut, PullResponse, PushRequest, PushResponse, RegisterRequest, SyncRequest,
    SyncResponse, SubscribeRequest, UnsubscribeRequest, VapidPublicOut,
};

/// In-process SSE wake-up fan-out, one broadcast channel per group.
/// Wakes carry only `seq` ("go pull") — the pull is the source of truth, so a
/// missed/lagged wake is harmless: the client's 20 s poll still catches up.
/// Capacity 64: at this scale a subscriber cannot lag 64 wakes behind.
/// ponytail: in-process like the Python event_bus; a real relay network would
/// need a broker (the boxes discussion), not more capacity.
#[derive(Clone, Default)]
struct EventBus {
    channels: Arc<Mutex<HashMap<String, broadcast::Sender<u64>>>>,
}

impl EventBus {
    /// No-op when the group has no live subscribers (the common case: push
    /// with nobody watching).
    fn publish(&self, group_id: &str, seq: u64) {
        if let Some(tx) = self.channels.lock().unwrap().get(group_id) {
            let _ = tx.send(seq); // Err only if all receivers dropped
        }
    }

    fn subscribe(&self, group_id: &str) -> broadcast::Receiver<u64> {
        self.channels
            .lock()
            .unwrap()
            .entry(group_id.to_string())
            .or_insert_with(|| broadcast::channel(64).0)
            .subscribe()
    }
}

#[derive(Clone)]
pub struct Config {
    pub api_key: String,
    /// Public key embedded in the mobile app at build time. Grants normal app
    /// access (groups still require their per-group token, stats are readable)
    /// but NEVER the admin endpoints (donations total). Empty = disabled.
    pub app_key: String,
    pub vapid_private_key: String,
    pub vapid_subject: String,
    pub cors_origins: Vec<String>,
    pub port: u16,
    pub data_file: String,
    pub static_dir: String,
    pub version: String,
    // Quota limits. All of them are PER CLIENT (proxy-observed IP) since
    // 2026-11-11 and are enforced in `rate_scope` + the handlers: the public
    // APP_KEY shipped in the APK identifies nobody, so a budget per caller is
    // the only control that exists. See rate.rs.
    pub max_groups_per_key: u64,
    pub max_ops_per_group: u64,
    pub max_writes_per_min: u64,
    pub max_sse_per_key: u64,
    /// Share-code lookups per client per minute: 8-char codes are the only
    /// secret a group has, so guessing them must not be free.
    pub max_resolves_per_min: u64,
    /// Escape hatch for load tests and LAN-only instances (`RATE_LIMIT=0`).
    pub rate_limit_enabled: bool,
    /// Android App Links (`/.well-known/assetlinks.json`). Empreintes SEPAREES PAR
    /// DES VIRGULES, avec ou sans deux-points. Vide = fichier non servi (une prod
    /// mal configuree ne publie pas d'affirmation fausse).
    /// Apres activation de Play App Signing, mettre l'empreinte de la CLE
    /// D'APPLICATION publiee par Google, pas seulement celle de l'upload key.
    pub asset_links_fingerprints: String,
    pub android_package: String,
}

#[derive(Clone)]
struct AppState {
    db: Db,
    cfg: Arc<Config>,
    push_cfg: Arc<PushConfig>,
    events: EventBus,
    /// Per-client token buckets (writes, registrations, code lookups).
    limiter: Arc<rate::Limiter>,
    /// Concurrent wake streams per client.
    streams: Arc<rate::Streams>,
    /// Stored ops per group, cached after the first write (see assert_group_capacity).
    op_counts: Arc<Mutex<HashMap<String, i64>>>,
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

fn load_config() -> Config {
    let cors = env("CORS_ORIGINS", "http://localhost:3060,http://localhost:8065");
    Config {
        api_key: env("API_KEY", ""),
        app_key: env("APP_KEY", ""),
        vapid_private_key: env("VAPID_PRIVATE_KEY", ""),
        vapid_subject: env("VAPID_SUBJECT", "mailto:admin@example.com"),
        cors_origins: cors.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        port: env("PORT", "8001").parse().unwrap_or(8001),
        data_file: env("DATA_FILE", "ardoise.db").into(),
        static_dir: env("STATIC_DIR", "frontend-react/dist").into(),
        version: "0.1.0".into(),
        max_groups_per_key: env("MAX_GROUPS_PER_KEY", "100").parse().unwrap_or(100),
        max_ops_per_group: env("MAX_OPS_PER_GROUP", "500000").parse().unwrap_or(500_000),
        max_writes_per_min: env("MAX_WRITES_PER_MIN", "60").parse().unwrap_or(60),
        max_sse_per_key: env("MAX_SSE_PER_KEY", "20").parse().unwrap_or(20),
        max_resolves_per_min: env("MAX_RESOLVES_PER_MIN", "30").parse().unwrap_or(30),
        rate_limit_enabled: env("RATE_LIMIT", "1") != "0",
        asset_links_fingerprints: env("ASSET_LINK_FINGERPRINTS", ""),
        android_package: env("ANDROID_PACKAGE", "fr.ouiouibaguette.ardoise"),
    }
}

/// Constant-time compare (length is not hidden — same as secrets.compare_digest).
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc ^ (x ^ y)) == 0
}

fn detail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": msg.into() }))).into_response()
}

/// 429 with the `Retry-After` the server actually needs, so a client backs off
/// by the real number instead of guessing (and hammering again).
fn too_many_requests(retry_after: u64, scope: &str) -> Response {
    let mut resp = detail(
        StatusCode::TOO_MANY_REQUESTS,
        format!("Trop de requetes ({scope}), reessaie dans {retry_after} s"),
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers_mut().insert("retry-after", v);
    }
    resp
}

/// Which budget a request spends, from its route shape. `None` = free:
/// reads (pull/stats/auth-check) are bounded by the group token, and one-shot
/// probes must stay usable for monitoring.
fn rate_scope(cfg: &Config, path: &str, method: &Method) -> Option<(&'static str, rate::Budget)> {
    if path.ends_with("/register") {
        return Some(("register", rate::Budget::per_hour(cfg.max_groups_per_key)));
    }
    if path.contains("/resolve/") {
        return Some(("resolve", rate::Budget::per_min(cfg.max_resolves_per_min)));
    }
    if method == Method::POST && (path.ends_with("/ops") || path.ends_with("/sync") || path.ends_with("/subscribe") || path.ends_with("/unsubscribe")) {
        return Some(("write", rate::Budget::per_min(cfg.max_writes_per_min)));
    }
    None
}

/// Ops accepted in ONE write request. 5 000 ops is roughly 750 Ko of JSON,
/// under axum's default 2 Mo body limit and far above a legitimate offline
/// catch-up. Abuse guard, not a product limit (like MAX_STREAM_GROUPS below).
const MAX_OPS_PER_REQUEST: usize = 5_000;

/// Storage ceiling per group (`MAX_OPS_PER_GROUP`). The count is read once per
/// group per process — a COUNT over 500 000 rows is not something to repeat on
/// every write — and then carried in memory. It never decreases: a group that
/// was once big stays counted, which is the conservative direction.
async fn assert_group_capacity(st: &AppState, group_id: &str, incoming: usize) -> Result<(), Response> {
    let limit = st.cfg.max_ops_per_group;
    if limit == 0 {
        return Ok(()); // 0 = plafond eteint
    }
    // Le guard doit mourir AVANT tout await : un MutexGuard<std::sync::Mutex>
    // tenu par-dessus un .await rend la future du handler non-Send, et axum
    // refuse alors l'handler tout entier (E0277, message opaque).
    let cached = st.op_counts.lock().unwrap().get(group_id).copied();
    let base = match cached {
        Some(n) => n,
        None => {
            let n = st
                .db
                .count_ops(group_id)
                .await
                .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let mut m = st.op_counts.lock().unwrap();
            m.insert(group_id.to_string(), n);
            n
        }
    };
    if base.saturating_add(incoming as i64) > limit as i64 {
        return Err(detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("Groupe plein : {} operations maximum ({} deja stockees)", limit, base),
        ));
    }
    Ok(())
}

fn bump_op_counts(st: &AppState, group_id: &str, accepted: usize) {
    if accepted == 0 {
        return;
    }
    *st.op_counts.lock().unwrap().entry(group_id.to_string()).or_insert(0) += accepted as i64;
}

/// One SSE ticket per open wake stream, released when the connection drops the
/// stream (the ticket lives in the stream's own state). `Ok(None)` when the
/// limiter is off: no cap, exactly the behaviour before budgets existed.
fn sse_ticket(st: &AppState, headers: &axum::http::HeaderMap) -> Result<Option<rate::StreamTicket>, Response> {
    if !st.cfg.rate_limit_enabled {
        return Ok(None);
    }
    let client = rate::client_key(headers);
    match st.streams.try_acquire(&client, st.cfg.max_sse_per_key) {
        Some(t) => Ok(Some(t)),
        None => Err(detail(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Trop de streams simultanes pour ce client (max {})", st.cfg.max_sse_per_key),
        )),
    }
}

// --- handlers: system ---

/// 503 (not a green "unhealthy" 200) so any monitor sees a DB outage as down.
async fn health(State(st): State<AppState>) -> Response {
    if st.db.health().await {
        Json(json!({ "status": "healthy", "commits": crate::db::Db::commit_count() }))
            .into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "unhealthy", "db": "unreachable" }))).into_response()
    }
}

async fn ping() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Instance gate (X-API-Key). No-op when no key is configured (dev mode).
/// Accepts the owner key (API_KEY) or the public app key (APP_KEY) — group
/// data stays protected by the per-group token on top of this.
async fn require_api_key(st: &AppState, headers: &axum::http::HeaderMap) -> Result<(), Response> {
    if st.cfg.api_key.is_empty() && st.cfg.app_key.is_empty() {
        return Ok(());
    }
    let given = headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("");
    let owner = !st.cfg.api_key.is_empty() && ct_eq(given, &st.cfg.api_key);
    let app = !st.cfg.app_key.is_empty() && ct_eq(given, &st.cfg.app_key);
    if !owner && !app {
        return Err(detail(StatusCode::UNAUTHORIZED, "Mot de passe du serveur invalide"));
    }
    Ok(())
}

/// auth-check: the client confirms its key once before storing it. The
/// X-API-Key middleware on this route already rejected bad keys (401).
async fn auth_check() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Group-level gate: in production the caller must present the group's token.
/// `g` was already fetched for the 404 check, so the token is compared in
/// memory — one read query per request instead of two.
async fn check_group_token(st: &AppState, g: &db::Group, headers: &axum::http::HeaderMap) -> Result<(), Response> {
    if st.cfg.api_key.is_empty() {
        return Ok(());
    }
    let Some(token) = headers.get("x-group-token").and_then(|v| v.to_str().ok()) else {
        return Err(detail(StatusCode::FORBIDDEN, "Jeton de groupe requis"));
    };
    if token.as_bytes() != g.group_token.as_bytes() || !ct_eq(token, &g.group_token) {
        return Err(detail(StatusCode::FORBIDDEN, "Jeton de groupe invalide"));
    }
    // MAU heartbeat: one PK probe on a reader once the group is counted for
    // the month (steady state), one batched write on first sight of the month.
    // Never blocks the response on anything but that once-per-month write.
    st.db.heartbeat(&g.id).await;
    Ok(())
}

/// Donations panel: monthly active groups + owner-maintained donation total.
/// Read-only, API-key gated like the rest of /api/v1 — the numbers are meant
/// to be transparent, but the gate keeps anonymous scraping off the box.
async fn system_stats(State(st): State<AppState>) -> Json<Value> {
    let users = st.db.monthly_users().await.unwrap_or(0);
    let (donations, donations_goal, donations_month) = st
        .db
        .stats_meta()
        .await
        .unwrap_or((0.0, 50.0, String::new()));
    let tiers = st.db.capacity_tiers().await.unwrap_or_default();
    let (users_capacity, next_tier) = tier_capacity(&tiers, donations);
    Json(json!({
        "month": db::current_month(),
        "monthly_users": users,
        "users_capacity": users_capacity,
        "capacity_tiers": tiers
            .iter()
            .map(|(at, users)| json!({ "at": at, "users": users }))
            .collect::<Vec<Value>>(),
        "next_tier_at": next_tier.map(|t| t.0),
        "next_tier_users": next_tier.map(|t| t.1),
        "monthly_donations": donations,
        // Legacy target for clients that do not know the ladder yet.
        "donations_goal": donations_goal,
        "donations_month": donations_month,
        "currency": "EUR",
    }))
}

/// Capacity ladder: the highest tier whose price is reached by this month's
/// donations. `at_eur = 0` is the base capacity the infra already absorbs
/// without any donation, so a month of 0 EUR still claims that many users.
/// Returns the reached capacity and the next tier to aim for (None at the top).
pub fn tier_capacity(tiers: &[(f64, i64)], donations: f64) -> (u64, Option<(f64, i64)>) {
    let mut reached: Option<(f64, i64)> = None;
    let mut next: Option<(f64, i64)> = None;
    for t in tiers {
        if t.0 <= donations {
            reached = Some(*t);
        } else {
            next = Some(*t);
            break;
        }
    }
    (reached.map(|t| t.1.max(0) as u64).unwrap_or(0), next)
}

/// Owner key only (the public APP_KEY must never reach the admin routes).
fn is_owner(st: &AppState, headers: &axum::http::HeaderMap) -> bool {
    if st.cfg.api_key.is_empty() {
        return true; // dev mode: no owner key configured
    }
    let given = headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("");
    ct_eq(given, &st.cfg.api_key)
}

#[derive(serde::Deserialize)]
struct DonationsBody {
    amount: f64,
    #[serde(default)]
    month: Option<String>,
}

/// Owner-maintained: set this month's donation total (bar target/actual in
/// the app's settings panel). OWNER KEY ONLY: the public app key is rejected
/// so nobody with the decompiled APK can rewrite the public counters.
async fn set_donations(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<DonationsBody>,
) -> Result<Json<Value>, Response> {
    if !is_owner(&st, &headers) {
        return Err(detail(StatusCode::FORBIDDEN, "Clé administrateur requise"));
    }
    if body.amount < 0.0 {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "amount: >= 0"));
    }
    let month = body.month.clone().unwrap_or_else(db::current_month);
    st.db
        .set_donations(body.amount, &month)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "status": "ok", "amount": body.amount, "month": month })))
}

#[derive(serde::Deserialize)]
struct TiersBody {
    tiers: Vec<TierIn>,
}

#[derive(serde::Deserialize)]
struct TierIn {
    at: f64,
    users: i64,
}

/// Owner-maintained capacity ladder (EUR/month -> monthly users claimed).
/// Replaces the whole table atomically, so a bad payload cannot leave the
/// stats half-updated. Sorted, no duplicate price, no negative values.
async fn set_capacity_tiers(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<TiersBody>,
) -> Result<Json<Value>, Response> {
    if !is_owner(&st, &headers) {
        return Err(detail(StatusCode::FORBIDDEN, "Clé administrateur requise"));
    }
    if body.tiers.is_empty() {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "tiers: au moins un palier"));
    }
    if body.tiers.len() > 32 {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "tiers: 32 paliers maximum"));
    }
    let mut tiers: Vec<(f64, i64)> = Vec::with_capacity(body.tiers.len());
    for t in &body.tiers {
        if !t.at.is_finite() || t.at < 0.0 {
            return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "at: montant >= 0"));
        }
        if t.users < 0 {
            return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "users: >= 0"));
        }
        tiers.push((t.at, t.users));
    }
    tiers.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if tiers.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "tiers: montants dupliques"));
    }
    st.db
        .replace_capacity_tiers(&tiers)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "status": "ok",
        "tiers": tiers.iter().map(|(at, users)| json!({ "at": at, "users": users })).collect::<Vec<Value>>(),
    })))
}

// --- handlers: groups ---

async fn group_out(st: &AppState, g: &db::Group) -> Result<Json<GroupOut>, Response> {
    let gen = st.db.server_generation().await.map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(GroupOut {
        group_id: g.id.clone(),
        share_code: g.share_code.clone(),
        group_token: g.group_token.clone(),
        server_generation: gen,
    }))
}

/// Register a local group for sharing; idempotent (same share code).
async fn register_group(
    State(st): State<AppState>,
    Json(body): Json<RegisterRequest>,
) -> Result<Json<GroupOut>, Response> {
    if !(1..=36).contains(&body.group_id.chars().count()) {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "groupId: 1..=36 chars"));
    }
    let g = st
        .db
        .register_group(&body.group_id)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    group_out(&st, &g).await
}

/// Resolve a share code (case-insensitive) so another device can join.
async fn resolve_code(
    State(st): State<AppState>,
    Path(share_code): Path<String>,
) -> Result<Json<GroupOut>, Response> {
    match st.db.resolve_code(&share_code).await.map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))? {
        Some(g) => group_out(&st, &g).await,
        None => Err(detail(StatusCode::NOT_FOUND, "Code de partage introuvable")),
    }
}

async fn get_group(
    State(st): State<AppState>,
    Path(group_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Json<GroupOut>, Response> {
    // Always check group existence
    let g = st.db.get_group(&group_id).await.map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let Some(g) = g else {
        return Err(detail(StatusCode::NOT_FOUND, "Groupe non enregistre"));
    };
    check_group_token(&st, &g, &headers).await?;
    group_out(&st, &g).await
}

// --- handlers: sync ---

/// Push ops: idempotent append (dedup by op_id). Fan out notifications AFTER
/// the response, only for genuinely new live-sized batches, never for reseed.
async fn push_ops(
    State(st): State<AppState>,
    Path(group_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PushRequest>,
) -> Result<Json<PushResponse>, Response> {
    // Always check group existence
    let g = st
        .db
        .get_group(&group_id)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| detail(StatusCode::NOT_FOUND, "Groupe non enregistre"))?;
    check_group_token(&st, &g, &headers).await?;
    for o in &body.ops {
        if let Err(msg) = o.validate() {
            return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, msg));
        }
    }
    let (accepted, cursor) = st
        .db
        .push_ops(&group_id, &body.ops)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let n_accepted = accepted.len() as i64;
    bump_op_counts(&st, &group_id, accepted.len());
    if !accepted.is_empty() && accepted.len() <= pushmod::NOTIFY_MAX_BATCH && !body.reseed && pushmod::push_enabled(&st.push_cfg) {
        let actors: std::collections::HashSet<String> = accepted.iter().map(|o| o.actor.clone()).collect();
        let db = st.db.clone();
        let cfg = st.push_cfg.clone();
        let gid = group_id.clone();
        tokio::spawn(async move {
            pushmod::notify_group(db, cfg, &gid, actors, accepted).await;
        });
    }
    // SSE wake-up: genuinely new ops only (dedup and reseed pushes create no
    // new rows, so other devices have nothing to sync).
    if n_accepted > 0 && !body.reseed {
        st.events.publish(&group_id, cursor as u64);
    }
    Ok(Json(PushResponse { accepted: n_accepted, cursor }))
}

/// Push + pull in ONE round trip: applies `ops` with the exact push semantics
/// (idempotent dedup by opId, same 404 for an unregistered group, same
/// notification fan-out rules), then returns everything with seq > `since` —
/// including the ops just accepted, so the device learns the seq of its own
/// ops without a second request.
async fn sync_ops(
    State(st): State<AppState>,
    Path(group_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SyncRequest>,
) -> Result<Json<SyncResponse>, Response> {
    if body.since < 0 {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "since: >= 0"));
    }
    // Always check group existence
    let g = st
        .db
        .get_group(&group_id)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| detail(StatusCode::NOT_FOUND, "Groupe non enregistre"))?;
    check_group_token(&st, &g, &headers).await?;
    for o in &body.ops {
        if let Err(msg) = o.validate() {
            return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, msg));
        }
    }
    if body.ops.len() > MAX_OPS_PER_REQUEST {
        return Err(detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("ops: {} maximum par requete", MAX_OPS_PER_REQUEST),
        ));
    }
    assert_group_capacity(&st, &group_id, body.ops.len()).await?;
    let (accepted, rows, cursor) = st
        .db
        .sync_ops(&group_id, &body.ops, body.since)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let n_accepted = accepted.len() as i64;
    bump_op_counts(&st, &group_id, accepted.len());
    if !accepted.is_empty() && accepted.len() <= pushmod::NOTIFY_MAX_BATCH && !body.reseed && pushmod::push_enabled(&st.push_cfg) {
        let actors: std::collections::HashSet<String> = accepted.iter().map(|o| o.actor.clone()).collect();
        let db = st.db.clone();
        let cfg = st.push_cfg.clone();
        let gid = group_id.clone();
        tokio::spawn(async move {
            pushmod::notify_group(db, cfg, &gid, actors, accepted).await;
        });
    }
    if n_accepted > 0 && !body.reseed {
        st.events.publish(&group_id, cursor as u64);
    }
    let gen = st.db.server_generation().await.map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(SyncResponse {
        accepted: n_accepted,
        ops: rows.into_iter().map(|o| o.to_out()).collect(),
        cursor,
        server_generation: gen,
    }))
}

/// One SSE subscription: owns its broadcast receiver across `unfold`
/// iterations (the async block's state machine keeps the pending `recv()`
/// alive, so waker registration survives — a fresh `recv()` per poll would be
/// unregistered by `Recv::drop` and the wake-up would be lost).
struct Wake {
    rx: broadcast::Receiver<u64>,
    first: bool,
    /// Held for the life of the stream: dropping the connection releases it.
    /// Jamais lu — sa seule raison d'etre est son Drop quand le stream meurt.
    #[allow(dead_code)]
    ticket: Option<rate::StreamTicket>,
}

/// SSE wake stream for a group: `event: op` + `data: {"seq": N}` whenever new
/// rows land — a wake-up, not data (the client pulls). 15 s keepalive comment
/// like the Python endpoint. The stream never ends server-side; the client
/// closing it drops the receiver.
async fn group_events(
    State(st): State<AppState>,
    Path(group_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Always check group existence
    let g = match st.db.get_group(&group_id).await {
        Ok(Some(g)) => g,
        Ok(None) => return detail(StatusCode::NOT_FOUND, "Groupe non enregistre"),
        Err(e) => return detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err(resp) = check_group_token(&st, &g, &headers).await {
        return resp;
    }
    let ticket = match sse_ticket(&st, &headers) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let rx = st.events.subscribe(&group_id);
    let stream = futures_util::stream::unfold(Wake { rx, first: true, ticket }, |mut w| async move {
        if w.first {
            w.first = false;
            return Some((Ok::<_, Infallible>(Event::default().comment("connected")), w));
        }
        match w.rx.recv().await {
            Ok(seq) => Some((
                Ok(Event::default().event("op").data(format!("{{\"seq\":{seq}}}"))),
                w,
            )),
            // Lagged (subscriber fell >64 wakes behind): comment no-op for the
            // client; its next wake or 20 s poll re-syncs. Closed is
            // unreachable — senders live as long as the process.
            Err(broadcast::error::RecvError::Lagged(_)) => Some((Ok(Event::default().comment("lagged")), w)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    sse_response(stream)
}

/// Shared SSE response shape for both wake streams: 15 s keep-alive comment +
/// the headers nginx and the parity matrix check. Sse::into_response sets
/// Cache-Control: no-cache; axum 0.8 removed tuple IntoResponse, so the rest
/// goes through the builder. Starlette emits "text/event-stream; charset=utf-8"
/// — match it for A/B parity.
fn sse_response<S>(stream: S) -> Response
where
    S: futures_util::Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    let sse = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive"));
    let mut resp = sse.into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
    resp.headers_mut()
        .insert(HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no"));
    resp
}

/// One SSE wake-up stream for ALL of a user's groups: the connection-saving
/// endpoint (a user in G groups opens 1 stream instead of G). Frame:
/// `event: op` + `data: {"group":"<id>","seq":N}` — same wake-up semantics as
/// the per-group stream, plus which group fired. Rust-only: the Python
/// backend has no equivalent (documented divergence, context/07); the frontend
/// falls back to per-group streams on 404.
const MAX_STREAM_GROUPS: usize = 50; // ponytail: abuse cap, not a product limit

#[derive(Deserialize)]
struct MultiGroups {
    groups: Option<String>,
}

struct MultiWake {
    rx: tokio::sync::mpsc::Receiver<(String, u64)>,
    first: bool,
    /// Compte SSE rendu a la mort du stream (voir Wake.ticket).
    #[allow(dead_code)]
    ticket: Option<rate::StreamTicket>,
}

async fn user_events(
    State(st): State<AppState>,
    Query(q): Query<MultiGroups>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Dedupe, keep order.
    let mut ids: Vec<String> = Vec::new();
    for s in q.groups.as_deref().unwrap_or_default().split(',') {
        let s = s.trim();
        if !s.is_empty() && !ids.iter().any(|x| x == s) {
            ids.push(s.to_string());
        }
    }
    if ids.is_empty() {
        return detail(StatusCode::BAD_REQUEST, "paramètre 'groups' vide");
    }
    if ids.len() > MAX_STREAM_GROUPS {
        return detail(StatusCode::BAD_REQUEST, format!("max {MAX_STREAM_GROUPS} groupes par stream"));
    }
    // One token per stream: accept it if valid for ANY requested group, then
    // keep only those — a member of A must not be woken by B on the shared
    // stream, just because both were listed.
    if !st.cfg.api_key.is_empty() {
        let token = match headers.get("x-group-token").and_then(|v| v.to_str().ok()).map(|s| s.to_string()) {
            Some(t) => t,
            None => return detail(StatusCode::FORBIDDEN, "Jeton de groupe requis"),
        };
        let mut valid: Vec<String> = Vec::new();
        for id in &ids {
            match st.db.verify_group_token(id, &token).await {
                Ok(Some(_)) => valid.push(id.clone()),
                Ok(None) => {}, // token not valid for this group: skip it
                Err(e) => return detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }
        if valid.is_empty() {
            return detail(StatusCode::FORBIDDEN, "Jeton de groupe invalide");
        }
        ids = valid;
    }
    // Unknown ids are skipped (a stale local subscription must not kill the
    // stream); nothing known = 404, like the per-group endpoint.
    let mut known: Vec<String> = Vec::new();
    for id in &ids {
        match st.db.get_group(id).await {
            Ok(Some(_)) => known.push(id.clone()),
            Ok(None) => {}
            Err(e) => return detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }
    if known.is_empty() {
        return detail(StatusCode::NOT_FOUND, "Groupe non enregistre");
    }
    // One forwarder task per connection (not per group): it multiplexes the
    // G broadcast receivers and pushes wakes into a single mpsc that the SSE
    // body reads. Capacity 1: a wake carries no data, at most one pending
    // wake matters, the rest coalesce (the 20 s poll is the truth). The
    // forwarder exits when its send errors, i.e. when the client dropped the
    // stream, so no task outlives the connection.
    let (tx, rx) = tokio::sync::mpsc::channel::<(String, u64)>(1);
    let ticket = match sse_ticket(&st, &headers) {
        Ok(t) => t,
        Err(resp) => return resp,
    };    // Pin<Box<dyn Stream>>: select_all requires Unpin streams, and the
    // unfold below is not Unpin (the broadcast Receiver is not).
    let mut streams: Vec<std::pin::Pin<Box<dyn Stream<Item = (String, u64)> + Send>>> =
        Vec::new();
    for gid in known {
        let wrx = st.events.subscribe(&gid);
        // unfold, not poll_fn: the recv() future must stay alive across polls
        // or the waker registration is lost and publishes no longer wake it.
        // The receiver is passed by value and handed back as next state.
        // The (receiver, group name) pair is the unfold state: the closure
        // captures nothing, so each per-item future owns everything it uses.
        let s = futures_util::stream::unfold((wrx, gid), |(mut rx, name)| async move {
            loop {
                match rx.recv().await {
                    Ok(seq) => return Some(((name.clone(), seq), (rx, name))),
                    // Lagged (>64 wakes behind): drop this one wake and wait
                    // for the next; the client's next wake or 20 s poll
                    // re-syncs, same as the per-group stream.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    // Closed: that group's channel went away; end this stream.
                    // select_all keeps running on the remaining groups, like
                    // the old per-group forwarders.
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
        streams.push(Box::pin(s));
    }
    tokio::spawn(async move {
        let mut sel = futures_util::stream::select_all(streams);
        while let Some((name, seq)) = sel.next().await {
            if tx.send((name, seq)).await.is_err() {
                return;
            }
        }
    });
    let stream = futures_util::stream::unfold(MultiWake { rx, first: true, ticket }, |mut w| async move {
        if w.first {
            w.first = false;
            return Some((Ok::<_, Infallible>(Event::default().comment("connected")), w));
        }
        match w.rx.recv().await {
            Some((group, seq)) => Some((
                Ok(Event::default()
                    .event("op")
                    .data(serde_json::json!({ "group": group, "seq": seq }).to_string())),
                w,
            )),
            None => None,
        }
    });
    sse_response(stream)
}

#[derive(Deserialize)]
struct PullQuery {
    #[serde(default)]
    since: i64,
}

/// Pull ops with seq > since, in seq order.
async fn pull_ops(
    State(st): State<AppState>,
    Path(group_id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<PullQuery>,
) -> Result<Json<PullResponse>, Response> {
    if q.since < 0 {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "since: >= 0"));
    }
    // Always check group existence
    let g = st
        .db
        .get_group(&group_id)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| detail(StatusCode::NOT_FOUND, "Groupe non enregistre"))?;
    check_group_token(&st, &g, &headers).await?;
    let (rows, cursor) = st
        .db
        .pull_ops(&group_id, q.since)
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let gen = st.db.server_generation().await.map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(PullResponse {
        ops: rows.into_iter().map(|o| o.to_out()).collect(),
        cursor,
        server_generation: gen,
    }))
}

// --- handlers: push subscriptions ---

fn require_push_enabled(cfg: &Config) -> Result<(), Response> {
    if cfg.vapid_private_key.is_empty() {
        return Err(detail(StatusCode::SERVICE_UNAVAILABLE, "Notifications non configurees sur ce serveur"));
    }
    Ok(())
}

/// The applicationServerKey the browser needs to subscribe.
async fn vapid_public_key(State(st): State<AppState>) -> Result<Json<VapidPublicOut>, Response> {
    require_push_enabled(&st.cfg)?;
    match st.push_cfg.vapid_public_key() {
        Some(k) => Ok(Json(VapidPublicOut { public_key: k })),
        None => Err(detail(StatusCode::INTERNAL_SERVER_ERROR, "VAPID_PRIVATE_KEY mal formee")),
    }
}

/// Upsert keyed by endpoint; the client re-sends whenever its group list changes.
async fn subscribe(
    State(st): State<AppState>,
    Json(body): Json<SubscribeRequest>,
) -> Result<Json<Value>, Response> {
    require_push_enabled(&st.cfg)?;
    if let Err(msg) = wire::validate_endpoint(&body.endpoint) {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, msg));
    }
    if body.device_id.chars().count() > 64 {
        return Err(detail(StatusCode::UNPROCESSABLE_ENTITY, "deviceId: <=64 chars"));
    }
    st.db
        .upsert_sub(&db::Sub {
            endpoint: body.endpoint,
            p256dh: body.keys.p256dh,
            auth: body.keys.auth,
            device_id: body.device_id,
            group_ids: body.group_ids,
        })
        .await
        .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

/// Idempotent: unknown endpoints are a no-op.
async fn unsubscribe(
    State(st): State<AppState>,
    Json(body): Json<UnsubscribeRequest>,
) -> Result<Json<Value>, Response> {
    require_push_enabled(&st.cfg)?;
    let _ = st.db.delete_sub(&body.endpoint).await; // errors are a no-op, like Python's missing-row case
    Ok(Json(json!({ "ok": true })))
}

/// Test-only hook: `ardoise ece-cross <input.json> <out.bin> <out.jwt> <out.pub>`.
/// Encrypts input.payload for the input's subscription (keys in the JSON) so the
/// Python reference (pywebpush/http_ece) can decrypt it: cross-language
/// conformance check of the RFC 8291 aes128gcm wire format.
fn ece_cross(args: &[String]) -> ! {
    let (input, out_bin, out_jwt, out_pub) = match (args.get(2), args.get(3), args.get(4), args.get(5)) {
        (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
        _ => {
            eprintln!("usage: ardoise ece-cross <input.json> <out.bin> <out.jwt> <out.pub>");
            std::process::exit(2);
        }
    };
    let v: serde_json::Value = std::fs::read_to_string(input)
        .expect("lecture input.json")
        .parse()
        .expect("parse input.json");
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or(k).to_string();
    let cfg = PushConfig { vapid_private_key: get("vapid_private_key"), vapid_subject: get("vapid_subject") };
    let secret = pushmod::vapid_secret(&cfg).expect("clé VAPID invalide");
    let sub = db::Sub {
        endpoint: get("endpoint"),
        p256dh: get("p256dh"),
        auth: get("auth"),
        device_id: "cross".into(),
        group_ids: vec![],
    };
    let wire = pushmod::encrypt_ecce_aes128gcm(&sub, &get("payload")).expect("chiffrement ECE");
    let jwt = pushmod::vapid_jwt(&cfg, &secret, &sub.endpoint).expect("JWT VAPID");
    std::fs::write(out_bin, &wire).expect("écriture out.bin");
    std::fs::write(out_jwt, jwt).expect("écriture out.jwt");
    std::fs::write(out_pub, pushmod::vapid_public_key_bytes(&secret)).expect("écriture out.pub");
    println!("wire: {} octets", wire.len());
    std::process::exit(0);
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("ece-cross") {
        ece_cross(&args);
    }
    if args.get(1).map(String::as_str) == Some("purge") {
        purge_mode(&args).await;
        return;
    }
    let cfg = load_config();
    let db = db::open(&cfg.data_file).expect("failed to open database");
    let state = AppState {
        db,
        cfg: Arc::new(cfg.clone()),
        push_cfg: Arc::new(PushConfig {
            vapid_private_key: cfg.vapid_private_key.clone(),
            vapid_subject: cfg.vapid_subject.clone(),
        }),
        events: EventBus::default(),
        limiter: Arc::new(rate::Limiter::new()),
        streams: Arc::new(rate::Streams::new()),
        op_counts: Arc::new(Mutex::new(HashMap::new())),
    };

    let app = build_app(state);

    let addr = format!("0.0.0.0:{}", cfg.port);
    println!("ardoise listening on {addr} (db: {})", cfg.data_file);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await.expect("failed to bind");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            // SIGTERM too: systemctl stop sends TERM, and only a graceful
            // shutdown lets the SQLite connection close cleanly, which is
            // what checkpoints the WAL into the main .db file.
            let ctrl_c = tokio::signal::ctrl_c();
            let mut sigterm = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::terminate(),
            )
            .expect("failed to install SIGTERM handler");
            tokio::select! {
                _ = ctrl_c => {},
                _ = sigterm.recv() => {},
            }
            println!("shutting down");
        })
        .await
        .expect("server error");
}

fn build_app(state: AppState) -> Router {
    let cfg = state.cfg.clone();
    // Configured list = the allowed set; empty = local dev, allow anything.
    let cors = if cfg.cors_origins.is_empty() {
        CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any)
            // No allow_credentials: tower-http 0.6 asserts it cannot combine
            // with wildcard methods/headers (panics on poll_ready, e.g. via
            // tower::ServiceExt::oneshot), and the client uses X-API-Key — no
            // cookie-credentialed CORS in dev.
            // ponytail: if cookie auth ever appears, switch dev mode to an
            // explicit allow_headers list like the configured branch.
    } else {
        use axum::http::HeaderValue;
        let origins: Vec<HeaderValue> = cfg
            .cors_origins
            .iter()
            .filter_map(|o| HeaderValue::from_str(o).ok())
            .collect();
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS])
            .allow_headers([
                header::CONTENT_TYPE,
                header::AUTHORIZATION,
                axum::http::HeaderName::from_static("x-api-key"),
                header::ACCEPT,
            ])
            .allow_credentials(true)
    };

    // /system/ping is public (monitoring probe); everything else under
    // /api/v1 is gated, mirroring api_router's dependencies in v1/api.py.
    // Group tokens are enforced via a helper in each group-specific handler.
    let authed = Router::new()
        .route("/system/auth-check", get(auth_check))
        .route("/system/stats", get(system_stats))
        .route("/system/stats/donations", post(set_donations))
        .route("/system/stats/capacity-tiers", post(set_capacity_tiers))
        .route("/groups/register", post(register_group))
        .route("/groups/resolve/{share_code}", get(resolve_code))
        .route("/groups/{group_id}", get(get_group))
        .route("/groups/{group_id}/ops", post(push_ops).get(pull_ops))
        .route("/groups/{group_id}/sync", post(sync_ops))
        .route("/groups/events", get(user_events))
        .route("/groups/{group_id}/events", get(group_events))
        .route("/push/vapid-public-key", get(vapid_public_key))
        .route("/push/subscribe", post(subscribe))
        .route("/push/unsubscribe", post(unsubscribe))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(st), req: axum::extract::Request, next: axum::middleware::Next| async move {
                let headers = req.headers().clone();
                require_api_key(&st, &headers).await?;
                if st.cfg.rate_limit_enabled {
                    if let Some((scope, budget)) = rate_scope(&st.cfg, req.uri().path(), req.method()) {
                        let client = rate::client_key(&headers);
                        if let rate::Decision::Blocked { retry_after } =
                            st.limiter.check(scope, &client, budget)
                        {
                            return Err(too_many_requests(retry_after, scope));
                        }
                    }
                }
                Ok::<_, Response>(next.run(req).await)
            },
        ));

    let api = Router::new().route("/system/ping", get(ping)).merge(authed);

    Router::new()
        .route("/health", get(health))
        // Le fichier de verification est recupere par l'OS Android, pas par
        // l'app : il doit repondre sans cle API.
        .route("/.well-known/assetlinks.json", get(asset_links))
        .nest("/api/v1", api)
        // SPA fallback: everything else is the built frontend (dist/); a path
        // that is not a file returns index.html so the client-side router can
        // take over. Missing dir means statics 404 while /api keeps working.
        .fallback_service(
            tower_http::services::ServeDir::new(&cfg.static_dir)
                // .fallback (not .not_found_service) keeps the 200 status so
                // the SPA and its service worker treat deep links as normal
                // pages, like nginx's try_files ... /index.html.
                .fallback(tower_http::services::ServeFile::new(
                    std::path::Path::new(&cfg.static_dir).join("index.html"),
                )),
        )
        .layer(cors)
        .with_state(state)
}

/// `ardoise purge [--inactive-days N] [--apply]` — la maintenance qui fait
/// exister la phrase « vos donnees sont supprimees » de la politique de
/// confidentialite. SANS `--apply` il ne fait que reporter : la suppression est
/// un choix explicite, pas un defaut. A lancer avec le meme environnement que le
/// service (DATA_FILE), voir deploy/ardoise-purge.timer.
async fn purge_mode(args: &[String]) {
    let cfg = load_config();
    let days: i64 = args
        .iter()
        .position(|a| a == "--inactive-days")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(365);
    let apply = args.iter().any(|a| a == "--apply");
    let db = db::open(&cfg.data_file).expect("failed to open database");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let cutoff = now - days * 86_400_000;
    let stale = db.stale_groups(cutoff).await.expect("stale_groups");
    println!("ardoise purge : {} groupe(s) sans activite serveur depuis {days} jour(s)", stale.len());
    for a in &stale {
        println!(
            "  id={} code={} ops={} derniere_activite_ms={}",
            a.group_id, a.share_code, a.ops, a.last_activity_ms
        );
    }
    if !apply {
        println!("dry-run : rien n'a ete supprime. Relancer avec --apply.");
        return;
    }
    let (mut ops, mut subs) = (0i64, 0i64);
    for a in &stale {
        match db.purge_group(&a.group_id).await {
            Ok((o, r, w)) => {
                ops += o;
                subs += r;
                println!("  purge {} : {} ops, {} abonnements supprimes, {} reecrits", a.group_id, o, r, w);
            }
            Err(e) => eprintln!("  purge {} echouee : {}", a.group_id, e),
        }
    }
    println!("{} groupe(s) purge(s), {} ops supprimees, {} abonnements supprimes", stale.len(), ops, subs);
}

/// `/.well-known/assetlinks.json` — verification des Android App Links : c'est ce
/// fichier qui laisse un lien https://ardoise…/join/CODE (le QR) ouvrir l'app
/// installee au lieu du navigateur.
///
/// Les empreintes viennent de l'environnement : avec Play App Signing, la cle qui
/// signe l'APK installe n'est PAS la cle d'upload, donc il faut declarer celle que
/// Google affiche dans la Console (les deux peuvent coexister dans la liste).
async fn asset_links(State(st): State<AppState>) -> Response {
    let fps: Vec<String> = st
        .cfg
        .asset_links_fingerprints
        .split(',')
        .map(|f| f.trim().to_uppercase().replace(':', ""))
        .filter(|f| f.len() == 64 && f.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|f| f.as_bytes().chunks(2).map(|b| std::str::from_utf8(b).unwrap_or("")).collect::<Vec<_>>().join(":"))
        .collect();
    if fps.is_empty() {
        // Pas configure : 404, et surtout pas un fichier vide dont l'echec de
        // verification serait silencieux cote Android.
        return detail(StatusCode::NOT_FOUND, "assetlinks non configure");
    }
    let body = json!([{
        "relation": ["delegate_permission/common.handle_all_urls"],
        "target": {
            "namespace": "android_app",
            "package_name": st.cfg.android_package,
            "sha256_fingerprints": fps,
        },
    }]);
    (
        [
            (header::CONTENT_TYPE, "application/assetlinks+json; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // oneshot: consume a Router without binding a port

    // Deep links (no file on disk) must return the SPA shell with a 200, like
    // nginx's try_files ... /index.html — a 404 here would break client-side
    // routing and the service worker's cache.
    #[tokio::test]
    async fn spa_fallback_serves_index_html_with_200_for_unknown_paths() {
        let app = build_app(test_state("spa"));
        for uri in ["/", "/deep/link/with/segments"] {
            let res = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "uri={uri}");
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&body[..], b"<html>shell</html>", "uri={uri}");
        }
    }

    fn test_state(tag: &str) -> AppState {
        let p = format!("/tmp/ardoise-maintest-{}-{}.db", std::process::id(), tag);
        let _ = std::fs::remove_file(&p);
        // Fake frontend dist so the SPA fallback is exercisable (see the
        // spa_fallback test).
        let static_dir = format!("/tmp/ardoise-maintest-{}-{}-static", std::process::id(), tag);
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(format!("{static_dir}/index.html"), "<html>shell</html>").unwrap();
        AppState {
            db: db::open(&p).unwrap(),
            cfg: Arc::new(Config {
                api_key: String::new(),
                app_key: String::new(),
                asset_links_fingerprints: String::new(),
                android_package: "fr.ouiouibaguette.ardoise".into(),
                max_resolves_per_min: 30,
                rate_limit_enabled: false,
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
                cors_origins: vec![],
                port: 0,
                data_file: p,
                static_dir,
                version: "t".into(),
                max_groups_per_key: 100,
                max_ops_per_group: 500000,
                max_writes_per_min: 60,
                max_sse_per_key: 20,
            }),
            push_cfg: Arc::new(PushConfig {
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
            }),
            events: EventBus::default(),
            limiter: Arc::new(rate::Limiter::new()),
            streams: Arc::new(rate::Streams::new()),
            op_counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn register(app: &Router, gid: &str) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/groups/register")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&json!({ "groupId": gid })).unwrap()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    fn op_json_for(op_id: &str, group: &str) -> Value {
        json!({
            "opId": op_id, "groupId": group, "entity": "expense", "entityId": "e1",
            "action": "create", "payload": {"amountCents": 5}, "actor": "dev",
            "lamport": 1, "createdAt": 1,
        })
    }

    fn op_json(op_id: &str) -> Value {
        op_json_for(op_id, "g1")
    }

    fn sync_req_to(group: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/groups/{group}/sync"))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap()
    }

    fn sync_req(body: Value) -> Request<Body> {
        sync_req_to("g1", body)
    }

    #[tokio::test]
    async fn sync_endpoint_returns_own_ops_in_one_round_trip() {
        let app = build_app(test_state("sync"));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        let res = app.clone().oneshot(sync_req(json!({ "ops": [op_json("o1")], "since": 0 }))).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert_eq!(v["accepted"], 1);
        assert_eq!(v["cursor"], 1);
        assert_eq!(v["ops"][0]["opId"], "o1");
        assert!(v["serverGeneration"].is_string());
        // Re-sync the same op: nothing accepted, empty window (since=1).
        let res = app.clone().oneshot(sync_req(json!({ "ops": [op_json("o1")], "since": 1 }))).await.unwrap();
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert_eq!(v["accepted"], 0);
        assert_eq!(v["cursor"], 1);
        assert_eq!(v["ops"].as_array().unwrap().len(), 0);
        // Unregistered group: 404 like /ops.
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/groups/ghost/sync")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&json!({ "ops": [], "since": 0 })).unwrap()))
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::NOT_FOUND);
        // since < 0: clean 422, never a 500.
        let res = app.clone().oneshot(sync_req(json!({ "ops": [], "since": -1 }))).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn events_endpoint_serves_sse_for_registered_group() {
        let app = build_app(test_state("events"));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        let req = Request::builder().uri("/api/v1/groups/g1/events").body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/event-stream"));
        assert_eq!(res.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert_eq!(res.headers().get(HeaderName::from_static("x-accel-buffering")).unwrap(), "no");
        // Body is an infinite stream: header check only; dropping the
        // response drops the receiver.
        // Unregistered group: 404, never a stream.
        let req = Request::builder().uri("/api/v1/groups/ghost/events").body(Body::empty()).unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn multi_events_one_stream_and_error_paths() {
        let app = build_app(test_state("multi"));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        assert_eq!(register(&app, "g2").await, StatusCode::OK);
        // Dedupe + unknown ids are skipped: g1 appears twice, ghost is not
        // registered — the stream still opens for the two known groups.
        let req = Request::builder()
            .uri("/api/v1/groups/events?groups=g1,g2,ghost,g1%20")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"));
        // Body is an infinite stream: header check only; dropping the response
        // drops the receivers and the forwarder tasks.
        // Unknown-only list: 404. Empty list: 400.
        let req = Request::builder().uri("/api/v1/groups/events?groups=ghost").body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::NOT_FOUND);
        let req = Request::builder().uri("/api/v1/groups/events?groups=,,").body(Body::empty()).unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn multi_events_wake_names_its_group() {
        use futures_util::StreamExt;
        let app = build_app(test_state("multiwake"));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        assert_eq!(register(&app, "g2").await, StatusCode::OK);
        let req = Request::builder()
            .uri("/api/v1/groups/events?groups=g1,g2")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let mut stream = res.into_body().into_data_stream();
        // A push to g2 must wake the stream naming g2 — and g1 must stay quiet.
        let res = app
            .clone()
            .oneshot(sync_req_to("g2", json!({ "ops": [op_json_for("w1", "g2")], "since": 0 })))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let mut buf = String::new();
        let deadline = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(deadline);
        loop {
            if buf.contains("\"group\":\"g2\"") {
                break;
            }
            tokio::select! {
                _ = &mut deadline => panic!("no g2 wake within 2s; got: {buf}"),
                Some(chunk) = stream.next() => buf.push_str(&String::from_utf8_lossy(&chunk.expect("stream ended"))),
            }
        }
        assert!(!buf.contains("\"group\":\"g1\""), "g1 must not be woken by a g2 push");
    }

    #[tokio::test]
    async fn event_bus_wakes_subscriber_and_noops_without() {
        let bus = EventBus::default();
        let mut rx = bus.subscribe("g1");
        bus.publish("g1", 42);
        let v = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.unwrap().unwrap();
        assert_eq!(v, 42);
        bus.publish("ghost", 1); // no subscribers: no-op, no panic
    }

    // --- Group token tests ---

    fn test_state_with_key(tag: &str) -> AppState {
        let p = format!("/tmp/ardoise-maintest-gt-{}-{}.db", std::process::id(), tag);
        let _ = std::fs::remove_file(&p);
        let static_dir = format!("/tmp/ardoise-maintest-gt-{}-{}-static", std::process::id(), tag);
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(format!("{static_dir}/index.html"), "<html>shell</html>").unwrap();
        AppState {
            db: db::open(&p).unwrap(),
            cfg: Arc::new(Config {
                api_key: "test_server_key".into(),
                app_key: String::new(),
                asset_links_fingerprints: String::new(),
                android_package: "fr.ouiouibaguette.ardoise".into(),
                max_resolves_per_min: 30,
                rate_limit_enabled: false,
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
                cors_origins: vec![],
                port: 0,
                data_file: p,
                static_dir,
                version: "t".into(),
                max_groups_per_key: 100,
                max_ops_per_group: 500000,
                max_writes_per_min: 60,
                max_sse_per_key: 20,
            }),
            push_cfg: Arc::new(PushConfig {
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
            }),
            events: EventBus::default(),
            limiter: Arc::new(rate::Limiter::new()),
            streams: Arc::new(rate::Streams::new()),
            op_counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn app_with_key(tag: &str) -> Router {
        build_app(test_state_with_key(tag))
    }

    /// State with BOTH keys configured: owner key (API_KEY) + public app key (APP_KEY).
    fn app_with_keys(tag: &str) -> Router {
        let p = format!("/tmp/ardoise-maintest-keys-{}-{}.db", std::process::id(), tag);
        let _ = std::fs::remove_file(&p);
        let static_dir = format!("/tmp/ardoise-maintest-keys-{}-{}-static", std::process::id(), tag);
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(format!("{static_dir}/index.html"), "<html>shell</html>").unwrap();
        build_app(AppState {
            db: db::open(&p).unwrap(),
            cfg: Arc::new(Config {
                api_key: "test_server_key".into(),
                app_key: "test_app_key".into(),
                asset_links_fingerprints: String::new(),
                android_package: "fr.ouiouibaguette.ardoise".into(),
                max_resolves_per_min: 30,
                rate_limit_enabled: false,
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
                cors_origins: vec![],
                port: 0,
                data_file: p,
                static_dir,
                version: "t".into(),
                max_groups_per_key: 100,
                max_ops_per_group: 500000,
                max_writes_per_min: 60,
                max_sse_per_key: 20,
            }),
            push_cfg: Arc::new(PushConfig {
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
            }),
            events: EventBus::default(),
            limiter: Arc::new(rate::Limiter::new()),
            streams: Arc::new(rate::Streams::new()),
            op_counts: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn get_with_key(app: &Router, uri: &str, key: &str) -> StatusCode {
        let req = Request::builder()
            .uri(uri)
            .header("x-api-key", key)
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn app_key_grants_app_access_but_never_admin() {
        let app = app_with_keys("ak");
        // Stats: readable with the app key...
        assert_eq!(get_with_key(&app, "/api/v1/system/stats", "test_app_key").await, StatusCode::OK);
        // ...and with the owner key, but not without a key.
        assert_eq!(get_with_key(&app, "/api/v1/system/stats", "test_server_key").await, StatusCode::OK);
        let req = Request::builder().uri("/api/v1/system/stats").body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        // Group flow with the APP key: register is open (group token scopes it later)...
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/groups/register")
            .header("content-type", "application/json")
            .header("x-api-key", "test_app_key")
            .body(Body::from(r#"{"groupId": "appkey-g"}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let token = body["groupToken"].as_str().unwrap().to_string();

        // ...sync works with the app key + the group token (the code, not the key, protects data)...
        assert_eq!(
            sync_with_key(&app, "appkey-g", &token, "test_app_key", json!({ "ops": [], "since": 0 })).await,
            StatusCode::OK
        );
        // ...and a wrong group token is still rejected.
        assert_eq!(
            sync_with_key(&app, "appkey-g", "sk_g_wrong", "test_app_key", json!({ "ops": [], "since": 0 })).await,
            StatusCode::FORBIDDEN
        );

        // Admin: the APP key is REJECTED on the donations endpoint...
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/system/stats/donations")
                    .header("content-type", "application/json")
                    .header("x-api-key", "test_app_key")
                    .body(Body::from(r#"{"amount": 999}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        // ...the OWNER key is accepted.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/system/stats/donations")
                    .header("content-type", "application/json")
                    .header("x-api-key", "test_server_key")
                    .body(Body::from(r#"{"amount": 12.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    async fn sync_with_key(app: &Router, gid: &str, group_token: &str, api_key: &str, body: Value) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/groups/{gid}/sync"))
            .header("content-type", "application/json")
            .header("x-api-key", api_key)
            .header("x-group-token", group_token)
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    async fn stats_json(app: &Router) -> Value {
        let req = Request::builder()
            .uri("/api/v1/system/stats")
            .header("x-api-key", "test_server_key")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn stats_endpoint_counts_monthly_active_groups_and_donations() {
        let app = app_with_key("stats");
        // Registering does NOT count (only authenticated group traffic does).
        let (s1, b1) = register_with_token(&app, "stats-a").await;
        assert_eq!(s1, StatusCode::OK);
        let t1 = b1["groupToken"].as_str().unwrap().to_string();
        let (s2, b2) = register_with_token(&app, "stats-b").await;
        assert_eq!(s2, StatusCode::OK);
        let t2 = b2["groupToken"].as_str().unwrap().to_string();

        let v = stats_json(&app).await;
        assert_eq!(v["monthly_users"], 0);
        // Base tier (at_eur = 0): the infra already absorbs this many users.
        assert_eq!(v["users_capacity"], 80000);
        assert_eq!(v["next_tier_at"], 12.0, "next ladder step to aim for");
        assert_eq!(v["next_tier_users"], 120000);
        assert_eq!(v["monthly_donations"], 0.0);
        assert_eq!(v["donations_goal"], 50.0);
        assert_eq!(v["currency"], "EUR");
        assert_eq!(v["month"], db::current_month());

        // First sync of a group counts it; a second sync does not double-count.
        assert_eq!(
            sync_with_token(&app, "stats-a", &t1, json!({ "ops": [], "since": 0 })).await,
            StatusCode::OK
        );
        assert_eq!(
            sync_with_token(&app, "stats-a", &t1, json!({ "ops": [], "since": 0 })).await,
            StatusCode::OK
        );
        assert_eq!(
            sync_with_token(&app, "stats-b", &t2, json!({ "ops": [], "since": 0 })).await,
            StatusCode::OK
        );
        let v = stats_json(&app).await;
        assert_eq!(v["monthly_users"], 2, "one row per group per month");

        // Owner sets the month's donation total; the panel reads it back.
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/system/stats/donations")
            .header("content-type", "application/json")
            .header("x-api-key", "test_server_key")
            .body(Body::from(r#"{"amount": 12.5}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = stats_json(&app).await;
        assert_eq!(v["monthly_donations"], 12.5);
        assert_eq!(v["donations_month"], db::current_month());
        // 12.5 EUR reaches the 12 EUR step: capacity is that step, not a
        // linear extrapolation.
        assert_eq!(v["users_capacity"], 120000);
        assert_eq!(v["next_tier_at"], Value::Null, "default ladder top reached");

        // Negative amount: clean 422, never a 500.
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/system/stats/donations")
            .header("content-type", "application/json")
            .header("x-api-key", "test_server_key")
            .body(Body::from(r#"{"amount": -1}"#))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );

        // Without the instance password: 401 like the rest of /api/v1.
        let req = Request::builder().uri("/api/v1/system/stats").body(Body::empty()).unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn tier_capacity_takes_the_highest_reached_step() {
        let tiers = [(0.0, 80000), (12.0, 120000), (30.0, 200000)];
        assert_eq!(tier_capacity(&tiers, 0.0), (80000, Some((12.0, 120000))));
        assert_eq!(tier_capacity(&tiers, 11.99), (80000, Some((12.0, 120000))));
        assert_eq!(tier_capacity(&tiers, 12.0), (120000, Some((30.0, 200000))));
        assert_eq!(tier_capacity(&tiers, 29.99), (120000, Some((30.0, 200000))));
        assert_eq!(tier_capacity(&tiers, 30.0), (200000, None));
        assert_eq!(tier_capacity(&tiers, 9999.0), (200000, None), "above the top step");
        // No base row at all -> nothing claimed until the first step.
        assert_eq!(tier_capacity(&[(12.0, 120000)], 0.0), (0, Some((12.0, 120000))));
        assert_eq!(tier_capacity(&[], 50.0), (0, None), "empty ladder = no claim");
    }

    async fn post_tiers(app: &Router, key: &str, body: &str) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/system/stats/capacity-tiers")
            .header("content-type", "application/json")
            .header("x-api-key", key)
            .body(Body::from(body.to_string()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn capacity_tiers_are_owner_only_and_replace_the_ladder() {
        let app = app_with_keys("tiers");
        // The public app key can read stats but never rewrite the ladder.
        assert_eq!(
            post_tiers(&app, "test_app_key", r#"{"tiers":[{"at":0,"users":1}]}"#).await,
            StatusCode::FORBIDDEN
        );
        // Validation: empty list, duplicate amounts, negative amounts.
        assert_eq!(
            post_tiers(&app, "test_server_key", r#"{"tiers":[]}"#).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post_tiers(&app, "test_server_key", r#"{"tiers":[{"at":0,"users":1},{"at":0,"users":2}]}"#).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post_tiers(&app, "test_server_key", r#"{"tiers":[{"at":-5,"users":1}]}"#).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post_tiers(&app, "test_server_key", r#"{"tiers":[{"at":12,"users":-1}]}"#).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Rejected writes left the seeded ladder intact.
        let v = stats_json(&app).await;
        assert_eq!(v["users_capacity"], 80000);
        assert_eq!(v["capacity_tiers"].as_array().unwrap().len(), 2);

        // Owner writes a new ladder (given unsorted: the server sorts it).
        assert_eq!(
            post_tiers(
                &app,
                "test_server_key",
                r#"{"tiers":[{"at":30,"users":200000},{"at":0,"users":80000},{"at":12,"users":120000}]}"#
            )
            .await,
            StatusCode::OK
        );
        let v = stats_json(&app).await;
        let ladder = v["capacity_tiers"].as_array().unwrap();
        assert_eq!(ladder.len(), 3, "replaced, not appended");
        assert_eq!(ladder[0]["at"], 0.0);
        assert_eq!(ladder[2]["users"], 200000);

        // A donation lands on its step and announces the next one.
        assert_eq!(
            post_tiers(&app, "test_server_key", r#"{"tiers":[{"at":0,"users":80000},{"at":12,"users":120000},{"at":30,"users":200000}]}"#).await,
            StatusCode::OK
        );
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/system/stats/donations")
            .header("content-type", "application/json")
            .header("x-api-key", "test_server_key")
            .body(Body::from(r#"{"amount": 30}"#))
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);
        let v = stats_json(&app).await;
        assert_eq!(v["users_capacity"], 200000);
        assert_eq!(v["next_tier_at"], Value::Null);
    }

    async fn register_with_token(app: &Router, gid: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/groups/register")
            .header("content-type", "application/json")
            .header("x-api-key", "test_server_key")
            .body(Body::from(serde_json::to_string(&json!({ "groupId": gid })).unwrap()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        (status, v)
    }

    async fn sync_with_token(app: &Router, gid: &str, group_token: &str, body: Value) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/groups/{gid}/sync"))
            .header("content-type", "application/json")
            .header("x-api-key", "test_server_key")
            .header("x-group-token", group_token)
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    async fn pull_with_token(app: &Router, gid: &str, group_token: &str) -> StatusCode {
        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/groups/{gid}/ops?since=0"))
            .header("x-api-key", "test_server_key")
            .header("x-group-token", group_token)
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn group_token_is_generated_and_returned_on_register() {
        let app = app_with_key("gen1");
        let (status, body) = register_with_token(&app, "gtoken-test").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["groupId"], "gtoken-test");
        assert!(body["shareCode"].is_string());
        assert!(body["groupToken"].is_string(), "groupToken must be in response");
        let token = body["groupToken"].as_str().unwrap();
        assert!(token.starts_with("sk_g_"), "token must have sk_g_ prefix");
        assert!(token.len() >= 40, "token must be long enough");
    }

    #[tokio::test]
    async fn group_token_allows_access_to_sync() {
        let app = app_with_key("sync");
        let (status, body) = register_with_token(&app, "gtoken-sync").await;
        assert_eq!(status, StatusCode::OK);
        let token = body["groupToken"].as_str().unwrap().to_string();
        
        // Correct token → 200
        let op = json!({"opId": "s1", "groupId": "gtoken-sync", "entity": "group", "entityId": "gtoken-sync", "action": "create", "payload": {}, "actor": "test", "lamport": 1, "createdAt": 1});
        let res = sync_with_token(&app, "gtoken-sync", &token, json!({ "ops": [op], "since": 0 })).await;
        assert_eq!(res, StatusCode::OK, "correct token should allow access");
        
        // Wrong token → 403
        let res = sync_with_token(&app, "gtoken-sync", "sk_g_wrong_token_xyz", json!({ "ops": [], "since": 0 })).await;
        assert_eq!(res, StatusCode::FORBIDDEN, "wrong token should be rejected");
        
        // No token → 403
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/groups/gtoken-sync/sync")
            .header("content-type", "application/json")
            .header("x-api-key", "test_server_key")
            .body(Body::from(serde_json::to_string(&json!({ "ops": [], "since": 0 })).unwrap()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "missing token should be rejected");
    }

    #[tokio::test]
    async fn group_token_allows_access_to_pull() {
        let app = app_with_key("pull");
        let (status, body) = register_with_token(&app, "gtoken-pull").await;
        assert_eq!(status, StatusCode::OK);
        let token = body["groupToken"].as_str().unwrap().to_string();
        
        // Correct token → 200
        let res = pull_with_token(&app, "gtoken-pull", &token).await;
        assert_eq!(res, StatusCode::OK, "correct token should allow pull");
        
        // Wrong token → 403
        let res = pull_with_token(&app, "gtoken-pull", "sk_g_wrong").await;
        assert_eq!(res, StatusCode::FORBIDDEN, "wrong token should be rejected on pull");
    }

    #[tokio::test]
    async fn different_tokens_different_groups() {
        let app = app_with_key("diff");
        
        // Register group A
        let (_, body_a) = register_with_token(&app, "gtoken-A").await;
        let token_a = body_a["groupToken"].as_str().unwrap().to_string();
        
        // Register group B
        let (_, body_b) = register_with_token(&app, "gtoken-B").await;
        let token_b = body_b["groupToken"].as_str().unwrap().to_string();
        
        // Token A should not work for group B
        let res = pull_with_token(&app, "gtoken-B", &token_a).await;
        assert_eq!(res, StatusCode::FORBIDDEN, "group A token should not work for group B");
        
        // Token B should work for group B
        let res = pull_with_token(&app, "gtoken-B", &token_b).await;
        assert_eq!(res, StatusCode::OK, "group B token should work for group B");
    }

    #[tokio::test]
    async fn user_events_token_scoped_to_valid_groups() {
        let app = app_with_key("multi-gt");
        let (_, body_a) = register_with_token(&app, "mu-A").await;
        let token_a = body_a["groupToken"].as_str().unwrap().to_string();
        register_with_token(&app, "mu-B").await;
        // Token of A on B alone: forbidden (cross-group leak closed)...
        let req = Request::builder()
            .uri("/api/v1/groups/events?groups=mu-B")
            .header("x-api-key", "test_server_key")
            .header("x-group-token", &token_a)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
        // ...but A opens, and a mixed list opens (stream filtered to valid groups).
        let req = Request::builder()
            .uri("/api/v1/groups/events?groups=mu-A")
            .header("x-api-key", "test_server_key")
            .header("x-group-token", &token_a)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);
        let req = Request::builder()
            .uri("/api/v1/groups/events?groups=mu-A,mu-B")
            .header("x-api-key", "test_server_key")
            .header("x-group-token", &token_a)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn group_token_not_required_in_dev_mode() {
        // Dev mode: empty API key → no group token required
        let p = format!("/tmp/ardoise-maintest-{}-dev.db", std::process::id());
        let _ = std::fs::remove_file(&p);
        let static_dir = format!("/tmp/ardoise-maintest-{}-dev-static", std::process::id());
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(format!("{static_dir}/index.html"), "<html></html>").unwrap();
        let state = AppState {
            db: db::open(&p).unwrap(),
            cfg: Arc::new(Config {
                api_key: String::new(), // empty = dev mode
                app_key: String::new(), // dev state: no app key
                asset_links_fingerprints: String::new(),
                android_package: "fr.ouiouibaguette.ardoise".into(),
                max_resolves_per_min: 30,
                rate_limit_enabled: false,
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
                cors_origins: vec![],
                port: 0,
                data_file: p,
                static_dir,
                version: "t".into(),
                max_groups_per_key: 100,
                max_ops_per_group: 500000,
                max_writes_per_min: 60,
                max_sse_per_key: 20,
            }),
            push_cfg: Arc::new(PushConfig {
                vapid_private_key: String::new(),
                vapid_subject: "mailto:t@example.com".into(),
            }),
            events: EventBus::default(),
            limiter: Arc::new(rate::Limiter::new()),
            streams: Arc::new(rate::Streams::new()),
            op_counts: Arc::new(Mutex::new(HashMap::new())),
        };
        let app = build_app(state);
        
        // Register should work without API key in dev mode
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/groups/register")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&json!({ "groupId": "dev-test" })).unwrap()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "register should work in dev mode");
    }

    // --- Budgets par client (2026-11-11) : la APP_KEY est publique, donc le
    // seul controle d'abus possible est une cadence par client. ---

    /// Etat avec limiteur ACTIVE et petits budgets : un test de throttle coute
    /// quelques requetes, pas une charge.
    fn test_state_limited(
        tag: &str,
        writes_per_min: u64,
        resolves_per_min: u64,
        registers_per_hour: u64,
    ) -> AppState {
        let mut st = test_state(tag);
        let cfg = Arc::make_mut(&mut st.cfg);
        cfg.max_writes_per_min = writes_per_min;
        cfg.max_resolves_per_min = resolves_per_min;
        cfg.max_groups_per_key = registers_per_hour;
        cfg.rate_limit_enabled = true;
        st.limiter = Arc::new(rate::Limiter::new());
        st
    }

    fn sync_req_from(group: &str, op_id: &str, xff: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/groups/{group}/sync"))
            .header("content-type", "application/json")
            .header("x-forwarded-for", xff)
            .body(Body::from(serde_json::to_string(&json!({ "ops": [op_json(op_id)], "since": 0 })).unwrap()))
            .unwrap()
    }

    fn register_from(gid: &str, xff: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/v1/groups/register")
            .header("content-type", "application/json")
            .header("x-forwarded-for", xff)
            .body(Body::from(serde_json::to_string(&json!({ "groupId": gid })).unwrap()))
            .unwrap()
    }

    fn get_req(uri: &str, xff: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header("x-forwarded-for", xff)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn write_budget_blocks_the_burst_and_answers_with_retry_after() {
        let app = build_app(test_state_limited("rl-write", 2, 30, 100));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        let mut seen = Vec::new();
        let mut retry_after: Option<String> = None;
        for i in 0..4 {
            let res = app.clone().oneshot(sync_req_from("g1", &format!("o{i}"), "9.9.9.9")).await.unwrap();
            seen.push(res.status());
            if res.status() == StatusCode::TOO_MANY_REQUESTS && retry_after.is_none() {
                retry_after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(String::from);
            }
        }
        assert_eq!(
            seen,
            vec![StatusCode::OK, StatusCode::OK, StatusCode::TOO_MANY_REQUESTS, StatusCode::TOO_MANY_REQUESTS],
            "le budget d'ecriture n'est pas applique comme prevu"
        );
        let secs: u64 = retry_after.expect("un 429 doit porter Retry-After").parse().unwrap();
        assert!((1..=60).contains(&secs), "Retry-After = {secs}");
    }

    /// `RATE_LIMIT=0` : le comportement d'avant, garde pour les instances LAN et
    /// les tests de charge (rust/loadtest.py). Le test discrimination avant/apres.
    #[tokio::test]
    async fn limiter_off_lets_the_same_burst_through() {
        let app = build_app(test_state("rl-off")); // rate_limit_enabled: false
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        for i in 0..4 {
            let res = app.clone().oneshot(sync_req_from("g1", &format!("o{i}"), "9.9.9.9")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "requete {i} bloquee alors que le limiteur est eteint");
        }
    }

    #[tokio::test]
    async fn budgets_are_per_client_not_shared_across_the_whole_server() {
        let app = build_app(test_state_limited("rl-ip", 1, 30, 100));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        assert_eq!(app.clone().oneshot(sync_req_from("g1", "a1", "1.1.1.1")).await.unwrap().status(), StatusCode::OK);
        assert_eq!(app.clone().oneshot(sync_req_from("g1", "a2", "2.2.2.2")).await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            app.clone().oneshot(sync_req_from("g1", "a3", "1.1.1.1")).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS,
            "1.1.1.1 a depense son budget, pas celui de 2.2.2.2"
        );
    }

    /// Un appelant qui invente des entrees X-Forwarded-For ne doit pas pouvoir
    /// choisir le bucket ou il est compte : la DERNIERE entree est celle que
    /// Caddy a ajoutee, donc la seule fiable.
    #[tokio::test]
    async fn forged_forwarded_entries_do_not_buy_a_fresh_budget() {
        let app = build_app(test_state_limited("rl-xff", 1, 30, 100));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        assert_eq!(
            app.clone().oneshot(sync_req_from("g1", "b1", "1.2.3.4, 5.6.7.8")).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone().oneshot(sync_req_from("g1", "b2", "9.9.9.9, 8.8.8.8, 5.6.7.8")).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS,
            "les entrees Forgees ont donne un nouveau budget"
        );
    }

    /// Les codes de partage a 8 caracteres sont le seul secret d'un groupe :
    /// les deviner ne doit pas etre gratuit.
    #[tokio::test]
    async fn share_code_lookups_are_throttled_per_client() {
        let app = build_app(test_state_limited("rl-resolve", 60, 2, 100));
        for i in 0..2 {
            let res = app.clone().oneshot(get_req(&format!("/api/v1/groups/resolve/NOPE{i}"), "4.4.4.4")).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "lookup {i} doit repondre normalement");
        }
        let res = app.clone().oneshot(get_req("/api/v1/groups/resolve/NOPE2", "4.4.4.4")).await.unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(res.headers().contains_key("retry-after"));
        // Un autre client n'est pas penalise.
        assert_eq!(
            app.clone().oneshot(get_req("/api/v1/groups/resolve/NOPE3", "4.4.4.5")).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn group_registrations_are_throttled_per_client_and_generous_by_default() {
        let strict = build_app(test_state_limited("rl-reg-strict", 60, 30, 2));
        assert_eq!(strict.clone().oneshot(register_from("x1", "6.6.6.6")).await.unwrap().status(), StatusCode::OK);
        assert_eq!(strict.clone().oneshot(register_from("x2", "6.6.6.6")).await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            strict.clone().oneshot(register_from("x3", "6.6.6.6")).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        // Un device legitime qui cree 12 groupes d'affile n'est nulle part pres
        // du reglage par defaut (100/h).
        let normal = build_app(test_state_limited("rl-reg-normal", 60, 30, 100));
        for i in 0..12 {
            assert_eq!(register(&normal, &format!("n{i}")).await, StatusCode::OK, "device legitime bloque a {i}");
        }
    }

    /// Les lectures ne sont pas compteles : un client qui poll toutes les 20 s
    /// (ou qui rattrape un long hors-ligne) doit continuer a fonctionner.
    #[tokio::test]
    async fn reads_are_not_throttled_by_the_write_budget() {
        let app = build_app(test_state_limited("rl-reads", 2, 30, 100));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        for i in 0..10 {
            let res = app.clone().oneshot(get_req("/api/v1/groups/g1/ops?since=0", "7.7.7.7")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "pull {i} throttle par le budget d'ecriture");
        }
    }

    /// Etat avec plafonds explicites (ecrits/min, ops stockes par groupe,
    /// streams SSE simultanes par client), limiteur ACTIVE.
    fn test_state_caps(tag: &str, writes_per_min: u64, ops_per_group: u64, sse_per_client: u64) -> AppState {
        let mut st = test_state(tag);
        {
            let cfg = Arc::make_mut(&mut st.cfg);
            cfg.max_writes_per_min = writes_per_min;
            cfg.max_ops_per_group = ops_per_group;
            cfg.max_sse_per_key = sse_per_client;
            cfg.rate_limit_enabled = true;
        }
        st.limiter = Arc::new(rate::Limiter::new());
        st
    }

    /// Une seule requete d'ecriture ne peut pas charrier un stock infini :
    /// MAX_OPS_PER_REQUEST s'applique meme quand les budgets par client sont
    /// eteints (c'est une borne de charge, pas une cadence).
    #[tokio::test]
    async fn a_write_request_cannot_carry_more_than_the_batch_cap() {
        let app = build_app(test_state("rl-batch")); // rate_limit_enabled: false
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        let ops: Vec<Value> = (0..=MAX_OPS_PER_REQUEST).map(|i| op_json(&format!("big{i}"))).collect();
        let res = app.clone().oneshot(sync_req(json!({ "ops": ops, "since": 0 }))).await.unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE, "salve de {} ops acceptee", MAX_OPS_PER_REQUEST + 1);
        // Le rattrapage hors-ligne legitime passe toujours.
        let ok = app.clone().oneshot(sync_req(json!({ "ops": [op_json("small")], "since": 0 }))).await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn group_storage_cap_refuses_the_write_that_would_cross_it() {
        let app = build_app(test_state_caps("rl-storage", 10_000, 3, 20));
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        for i in 0..3 {
            let res = app.clone().oneshot(sync_req_from("g1", &format!("s{i}"), "3.3.3.3")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "ecriture {i} doit passer sous le plafond");
        }
        let res = app.clone().oneshot(sync_req_from("g1", "s3", "3.3.3.3")).await.unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE, "le 4e row depasse max_ops_per_group=3");
        // Le groupe n'est pas corrompu pour autant : les 3 rows sont lisibles.
        let pull = app.clone().oneshot(get_req("/api/v1/groups/g1/ops?since=0", "3.3.3.3")).await.unwrap();
        assert_eq!(pull.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(pull.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(v["ops"].as_array().expect("ops").len(), 3);
    }

    /// Un stream de reveil n'est jamais ferme par le serveur : sans compteur,
    /// un client pouve epuiser connexions + taches + receivers.
    #[tokio::test]
    async fn wake_streams_are_capped_per_client_and_released_when_the_stream_dies() {
        let st = test_state_caps("rl-sse", 10_000, 0, 1);
        let shared = st.clone();
        let app = build_app(st);
        assert_eq!(register(&app, "g1").await, StatusCode::OK);

        let r1 = app.clone().oneshot(get_req("/api/v1/groups/g1/events", "5.5.5.5")).await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(shared.streams.active_for("5.5.5.5"), 1);
        let r2 = app.clone().oneshot(get_req("/api/v1/groups/g1/events", "5.5.5.5")).await.unwrap();
        assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS, "second stream du meme client accepte");
        // Un autre client n'est pas penalise par les streams de celui-la.
        let r3 = app.clone().oneshot(get_req("/api/v1/groups/g1/events", "5.5.5.6")).await.unwrap();
        assert_eq!(r3.status(), StatusCode::OK);

        // Lacher la reponse detruit le corps du stream, donc le ticket.
        drop(r1);
        drop(r2);
        assert_eq!(shared.streams.active_for("5.5.5.5"), 0, "ticket SSE non rendu a la fermeture");
        let r4 = app.clone().oneshot(get_req("/api/v1/groups/g1/events", "5.5.5.5")).await.unwrap();
        assert_eq!(r4.status(), StatusCode::OK, "la place liberee doit etre reacquise");
        // Le stream multi-groupes est compte de la meme facon.
        let r5 = app.clone().oneshot(get_req("/api/v1/groups/events?groups=g1", "5.5.5.5")).await.unwrap();
        assert_eq!(r5.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(r3);
        drop(r4);
        drop(r5);
        assert_eq!(shared.streams.active_for("5.5.5.5"), 0);
    }

    /// RATE_LIMIT=0 laisse les streams libres, comme avant les budgets.
    #[tokio::test]
    async fn sse_cap_is_off_when_the_limiter_is_off() {
        let app = build_app(test_state("rl-sse-off")); // sse_per_client: 20 mais limiteur eteint
        assert_eq!(register(&app, "g1").await, StatusCode::OK);
        for i in 0..4 {
            let res = app.clone().oneshot(get_req("/api/v1/groups/g1/events", "6.6.6.6")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "stream {i} refuse alors que le limiteur est eteint");
        }
    }

    /// Le fichier de verification des App Links doit etre public (c'est l'OS qui
    /// le telecharge, sans cle API) et ne JAMAIS mentir : non configure = 404.
    #[tokio::test]
    async fn asset_links_is_public_and_only_when_configured() {
        let app = build_app(test_state("assetlinks-off"));
        let res = app.clone().oneshot(get_req("/.well-known/assetlinks.json", "8.8.8.8")).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "sans empreinte configuree, rien a publier");

        let mut st = test_state("assetlinks-on");
        {
            let cfg = Arc::make_mut(&mut st.cfg);
            cfg.asset_links_fingerprints =
                "f21867b6f205a1e0cb03e7a7f9140fac6c1b304a226fe16e1c74b5c4bc308347, pas-hexadecimal".into();
        }
        let app = build_app(st);
        let res = app.clone().oneshot(get_req("/.well-known/assetlinks.json", "8.8.8.8")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "la verification est faite sans cle API");
        assert_eq!(
            res.headers().get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/assetlinks+json; charset=utf-8")
        );
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(v[0]["relation"][0], "delegate_permission/common.handle_all_urls");
        assert_eq!(v[0]["target"]["namespace"], "android_app");
        assert_eq!(v[0]["target"]["package_name"], "fr.ouiouibaguette.ardoise");
        let prints = v[0]["target"]["sha256_fingerprints"].as_array().expect("tableau d'empreintes");
        assert_eq!(prints.len(), 1, "une entree invalide doit etre filtreee, pas publiee");
        let fp = prints[0].as_str().unwrap();
        assert!(fp.starts_with("F2:18:67:B6"), "empreinte normalee en paires majuscules : {fp}");
        assert_eq!(fp.chars().count(), 95, "64 hex -> 32 paires + 31 deux-points");
    }
}
