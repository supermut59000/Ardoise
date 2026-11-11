//! Per-client request budgets (token buckets) — the only real abuse control the
//! server had none of until now: the public APP_KEY is embedded in the APK, so
//! "who is calling" cannot be a secret and must be a *rate* instead.
//!
//! Client identity: the LAST `X-Forwarded-For` entry, which is the peer address
//! the reverse proxy (Caddy) observed — entries a client injects itself always
//! land on the left of that and are therefore ignored. Fallback: `X-Real-IP`,
//! then a shared anonymous bucket (direct LAN/dev access without a proxy).
//!
//! The map itself is a memory surface (random XFF values = new entry per
//! request), so it is bounded: past `MAX_BUCKETS` the stale buckets are pruned,
//! and if that is not enough every client shares one overflow budget per scope
//! (limits everyone a little rather than letting the box grow without bound).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Stale entries are dropped after this much idleness.
const IDLE_MS: u64 = 120_000;
/// Hard ceiling on tracked (scope, client) pairs.
const MAX_BUCKETS: usize = 5_000;

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Tokens available at once (the burst a client may spend immediately).
    pub capacity: f64,
    /// Tokens restored per second (the sustained rate).
    pub refill_per_sec: f64,
}

impl Budget {
    /// `per_min` requests sustained, with the same amount spendable in a burst.
    pub fn per_min(per_min: u64) -> Self {
        Budget { capacity: per_min.max(1) as f64, refill_per_sec: per_min.max(1) as f64 / 60.0 }
    }
    /// `per_hour` requests sustained (group creation: humans make a few).
    pub fn per_hour(per_hour: u64) -> Self {
        Budget { capacity: per_hour.max(1) as f64, refill_per_sec: per_hour.max(1) as f64 / 3600.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    /// `retry_after` = whole seconds until at least one token is back.
    Blocked { retry_after: u64 },
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    updated_ms: u64,
}

#[derive(Default)]
pub struct Limiter {
    buckets: Mutex<HashMap<String, Bucket>>,
    pruned_at_ms: Mutex<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Client key from request headers: the proxy-observed peer, not what the
/// client claims about itself.
pub fn client_key(headers: &axum::http::HeaderMap) -> String {
    if let Some(raw) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(last) = raw.rsplit(',').map(|s| s.trim()).find(|s| !s.is_empty()) {
            // 45 chars = the longest IPv6 text form; never store attacker-sized keys.
            let clipped: String = last.chars().take(45).collect();
            if !clipped.is_empty() {
                return clipped;
            }
        }
    }
    if let Some(raw) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let clipped: String = raw.trim().chars().take(45).collect();
        if !clipped.is_empty() {
            return clipped;
        }
    }
    "anon".to_string()
}

impl Limiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one token for `(scope, client)`. Public wrapper around the clock-injected
    /// core so tests can move time without sleeping.
    pub fn check(&self, scope: &str, client: &str, budget: Budget) -> Decision {
        self.check_at(now_ms(), scope, client, budget)
    }

    pub fn check_at(&self, now_ms: u64, scope: &str, client: &str, budget: Budget) -> Decision {
        let key = format!("{scope}|{client}");
        let mut map = self.buckets.lock().unwrap();

        // Periodic housekeeping, not on every request: a write request costs a
        // lock already, a full scan on top of it would be the slow path.
        let mut pruned_at = self.pruned_at_ms.lock().unwrap();
        if now_ms.saturating_sub(*pruned_at) >= IDLE_MS {
            map.retain(|_, b| now_ms.saturating_sub(b.updated_ms) < IDLE_MS);
            *pruned_at = now_ms;
        }
        drop(pruned_at);

        // Shared fallback when the map is full and pruning did not free enough:
        // everyone gets throttled together instead of the server growing buckets.
        let key = if map.len() >= MAX_BUCKETS && !map.contains_key(&key) {
            map.retain(|_, b| now_ms.saturating_sub(b.updated_ms) < IDLE_MS);
            if map.len() >= MAX_BUCKETS {
                format!("{scope}|__overflow__")
            } else {
                key
            }
        } else {
            key
        };

        let bucket = map.entry(key).or_insert(Bucket { tokens: budget.capacity, updated_ms: now_ms });
        let elapsed = now_ms.saturating_sub(bucket.updated_ms) as f64 / 1000.0;
        bucket.tokens = (bucket.tokens + elapsed * budget.refill_per_sec).min(budget.capacity);
        bucket.updated_ms = now_ms;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Decision::Allowed
        } else {
            let need = 1.0 - bucket.tokens;
            let secs = (need / budget.refill_per_sec).ceil() as u64;
            Decision::Blocked { retry_after: secs.max(1) }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().unwrap().len()
    }
}

/// Concurrent SSE streams per client (`MAX_SSE_PER_KEY`). A wake stream is
/// never closed by the server, so an unbounded number of them is the cheapest
/// way to exhaust a box: connections, tasks, broadcast receivers.
/// The ticket is carried in the stream's own state, so the count is released
/// exactly when the connection drops the stream.
#[derive(Default)]
pub struct Streams {
    active: Arc<Mutex<HashMap<String, u32>>>,
}

pub struct StreamTicket {
    active: Arc<Mutex<HashMap<String, u32>>>,
    client: String,
}

impl Streams {
    pub fn new() -> Self {
        Self::default()
    }

    /// `None` when this client is already at `max` (or the table is full).
    pub fn try_acquire(&self, client: &str, max: u64) -> Option<StreamTicket> {
        let max = (max.max(1)) as u32;
        let mut m = self.active.lock().unwrap();
        if m.len() >= MAX_BUCKETS && !m.contains_key(client) {
            return None; // same memory ceiling as the token buckets
        }
        if m.get(client).copied().unwrap_or(0) >= max {
            return None;
        }
        *m.entry(client.to_string()).or_insert(0) += 1;
        Some(StreamTicket { active: self.active.clone(), client: client.to_string() })
    }

    #[cfg(test)]
    pub fn active_for(&self, client: &str) -> u32 {
        self.active.lock().unwrap().get(client).copied().unwrap_or(0)
    }
}

impl Drop for StreamTicket {
    fn drop(&mut self) {
        // Poisoned lock or a lost entry: the count self-heals on the next
        // acquire, and a leaked slot only costs a refused stream.
        if let Ok(mut m) = self.active.lock() {
            if let Some(c) = m.get_mut(&self.client) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    m.remove(&self.client);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(xff: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", axum::http::HeaderValue::from_str(xff).unwrap());
        h
    }

    /// A client that injects its own X-Forwarded-For entries must NOT be able to
    /// pick the bucket it is counted in: the proxy-appended last entry wins.
    #[test]
    fn client_key_takes_the_proxy_appended_entry_not_the_claimed_one() {
        assert_eq!(client_key(&headers_with("1.2.3.4, 5.6.7.8")), "5.6.7.8");
        assert_eq!(client_key(&headers_with("9.9.9.9")), "9.9.9.9");
        // IPv4:port noise and blank padding are clipped, not stored verbatim.
        assert_eq!(client_key(&headers_with("1.1.1.1,   2.2.2.2  ")), "2.2.2.2");
        let long = format!("a,{}", "f".repeat(200));
        assert_eq!(client_key(&headers_with(&long)).len(), 45);
        let mut empty = axum::http::HeaderMap::new();
        empty.insert("x-forwarded-for", axum::http::HeaderValue::from_static(" , "));
        assert_eq!(client_key(&empty), "anon");
    }

    #[test]
    fn bucket_allows_the_burst_then_blocks_with_retry_after() {
        let l = Limiter::new();
        let b = Budget::per_min(3);
        for i in 0..3 {
            assert_eq!(l.check_at(1_000, "w", "1.1.1.1", b), Decision::Allowed, "request {i}");
        }
        // Empty bucket at 3 tokens/min => 20 s before the next whole token.
        assert_eq!(l.check_at(1_000, "w", "1.1.1.1", b), Decision::Blocked { retry_after: 20 });
    }

    #[test]
    fn bucket_refills_at_the_configured_rate() {
        let l = Limiter::new();
        let b = Budget::per_min(60); // 1 token per second
        for _ in 0..60 {
            assert_eq!(l.check_at(0, "w", "1.1.1.1", b), Decision::Allowed);
        }
        assert_eq!(l.check_at(0, "w", "1.1.1.1", b), Decision::Blocked { retry_after: 1 });
        // 2 s later: exactly 2 tokens, no more.
        assert_eq!(l.check_at(2_000, "w", "1.1.1.1", b), Decision::Allowed);
        assert_eq!(l.check_at(2_000, "w", "1.1.1.1", b), Decision::Allowed);
        assert_eq!(l.check_at(2_000, "w", "1.1.1.1", b), Decision::Blocked { retry_after: 1 });
    }

    /// Capacity is a ceiling: a client idle for an hour does not bank 60 minutes
    /// of writes and then unleash them.
    #[test]
    fn tokens_never_accumulate_past_capacity() {
        let l = Limiter::new();
        let b = Budget::per_min(60);
        assert_eq!(l.check_at(0, "w", "1.1.1.1", b), Decision::Allowed);
        for _ in 0..60 {
            assert_eq!(l.check_at(10_000_000, "w", "1.1.1.1", b), Decision::Allowed);
        }
        assert_eq!(l.check_at(10_000_000, "w", "1.1.1.1", b), Decision::Blocked { retry_after: 1 });
    }

    #[test]
    fn scopes_and_clients_have_separate_budgets() {
        let l = Limiter::new();
        let b = Budget::per_min(1);
        assert_eq!(l.check_at(0, "write", "1.1.1.1", b), Decision::Allowed);
        assert_eq!(l.check_at(0, "resolve", "1.1.1.1", b), Decision::Allowed);
        assert_eq!(l.check_at(0, "write", "2.2.2.2", b), Decision::Allowed);
        assert_eq!(l.check_at(0, "write", "1.1.1.1", b), Decision::Blocked { retry_after: 60 });
    }

    /// Random XFF values must not grow the server's memory without bound.
    #[test]
    fn tracked_clients_are_bounded_and_overflow_shares_one_budget() {
        let l = Limiter::new();
        let b = Budget::per_min(1);
        for i in 0..(MAX_BUCKETS + 500) {
            l.check_at(0, "write", &format!("10.0.{i}.1"), b);
        }
        // Ceiling = MAX_BUCKETS tracked clients plus the handful of shared
        // overflow keys (one per scope that reaches the ceiling).
        assert!(l.len() <= MAX_BUCKETS + 4, "buckets grew to {}", l.len());
        // Everyone in the overflow shares one budget: the (MAX_BUCKETS+500)th
        // client of the same burst is blocked, not granted a fresh bucket.
        assert_eq!(l.check_at(0, "write", "10.9.9.9", b), Decision::Blocked { retry_after: 60 });
    }

    #[test]
    fn idle_clients_are_pruned_out_of_the_map() {
        let l = Limiter::new();
        let b = Budget::per_min(10);
        for i in 0..50 {
            l.check_at(0, "write", &format!("172.16.0.{i}"), b);
        }
        assert_eq!(l.len(), 50);
        l.check_at(IDLE_MS, "probe", "keep-me", b); // triggers the housekeeping pass
        assert_eq!(l.len(), 1, "stale clients were not pruned: {}", l.len());
    }

    #[test]
    fn stream_tickets_are_capped_per_client_and_released_on_drop() {
        let s = Streams::new();
        let a = s.try_acquire("1.1.1.1", 2).expect("first stream");
        let b = s.try_acquire("1.1.1.1", 2).expect("second stream");
        assert_eq!(s.active_for("1.1.1.1"), 2);
        assert!(s.try_acquire("1.1.1.1", 2).is_none(), "third stream must be refused");
        // Another client is untouched by that client's streams.
        assert!(s.try_acquire("2.2.2.2", 2).is_some());
        drop(b);
        assert_eq!(s.active_for("1.1.1.1"), 1);
        assert!(s.try_acquire("1.1.1.1", 2).is_some());
        drop(a);
    }

    #[test]
    fn dropping_every_ticket_clears_the_client_from_the_table() {
        let s = Streams::new();
        let tickets: Vec<_> = (0..3).filter_map(|_| s.try_acquire("3.3.3.3", 3)).collect();
        assert_eq!(tickets.len(), 3);
        drop(tickets);
        assert_eq!(s.active_for("3.3.3.3"), 0);
    }

    /// Le plafond de memoire ne vaut que pour les tickets vraiment retenus : un
    /// ticket rendu libere sa place (une connexion fermee = une place de moins).
    #[test]
    fn stream_table_stops_growing_past_the_memory_ceiling() {
        let s = Streams::new();
        let mut held = vec![s.try_acquire("a", MAX_BUCKETS as u64).expect("first")];
        for i in 0..(MAX_BUCKETS + 100) {
            if let Some(t) = s.try_acquire(&format!("10.1.{i}.1"), 1) {
                held.push(t);
            }
        }
        assert!(held.len() <= MAX_BUCKETS + 1, "granted {} streams for a {}-entry ceiling", held.len(), MAX_BUCKETS);
        assert!(held.len() >= MAX_BUCKETS, "le plafond n'a jamais etre atteint : {}", held.len());
    }
}
