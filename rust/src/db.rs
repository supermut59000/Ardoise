//! SQLite storage layer. One writer + a small read-only pool behind
//! tokio::sync::Mutex (WAL mode: N readers + 1 writer, readers never block
//! the writer).
//! The locks are async so a contended wait queues the task instead of
//! parking a worker thread in a blocking std lock — that stall starved the
//! event loop at ~14k concurrent users (loadtest 2026-09-19).
//! Readers are fixed slots, each its own mutex: a slot is always released
//! by the guard's Drop, even if the task is cancelled mid-query. The old
//! pop/push design leaked a connection on cancellation and drained the
//! pool when a mass of clients disconnected at once (loadtest 2026-09-26).
//! ponytail: 8 fixed slots; bump READERS if reads ever contend.
//! Writes go through a group-commit batcher: a dedicated task owns the
//! writer connection, applies queued writes inside one transaction and
//! COMMITs every 100 ms (or 100 writes) — fewer commits, fewer fsyncs,
//! less disk wear. A caller is answered only AFTER the commit, so a crash
//! inside the window never ACKs a lost write (clients re-push, op_id dedup
//! absorbs it). Cost: a solo write waits the 50 ms grace; a burst up to
//! grace + window (150 ms) of write→ACK latency, invisible against
//! the clients' 20 s sync cadence.

use anyhow::Result;
use rand::rngs::OsRng;
use rand::Rng;
use rusqlite::{params, Connection, OpenFlags};
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::wire::OperationWire;

pub struct Group {
    pub id: String,
    pub share_code: String,
    pub group_token: String,
}

#[derive(Clone)]
pub struct Sub {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub device_id: String,
    pub group_ids: Vec<String>,
}

/// Unambiguous alphabet (no 0/O/1/I/L), matches the Python generator.
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// Activité serveur d'un groupe : la plus récente entre sa création, la dernière
/// op reçue et le dernier heartbeat mensuel. Les trois sont nécessaires : un
/// groupe peut être écoute sans écrire, et écrit sans etre compte actif ce mois-la.
#[derive(Debug, Clone)]
pub struct Activity {
    pub group_id: String,
    pub share_code: String,
    pub last_activity_ms: i64,
    pub ops: i64,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Generate a per-group access token: sk_g_ + 32 random bytes base64url-encoded.
/// Used as X-Group-Token header for group-level authorization.
pub fn generate_group_token() -> String {
    use base64::Engine;
    let mut buf = [0u8; 32];
    use rand::Rng;
    rand::thread_rng().fill(&mut buf);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&buf);
    format!("sk_g_{encoded}")
}

pub fn generate_code() -> String {
    let mut rng = OsRng;
    (0..8)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Current month as 'YYYY-MM' in UTC — a fixed boundary so the counter does
/// not drift with the server's timezone or DST changes.
pub fn current_month() -> String {
    let days = (now_ms() / 1_000) / 86_400;
    let (y, m) = days_to_ym(days);
    format!("{y:04}-{m:02}")
}

/// Days since the civil epoch (1970-01-01) to (year, month). Howard Hinnant's
/// civil-from-days algorithm; no chrono dependency for a two-field answer.
fn days_to_ym(days: i64) -> (i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m)
}

const READERS: usize = 8;

/// Commit window: a CONCURRENT burst of writes commits after 100 ms (or
/// 100 writes) — bursts are exactly where commit/fync volume (and disk
/// wear) comes from. A write that arrives to an empty queue waits
/// `GRACE_MS` for a following write before committing alone: steady rates
/// (20–900 writes/s) form bursts and batch, a truly idle write pays
/// `GRACE_MS` of latency, invisible against the clients' 20 s cadence.
const FLUSH_MS: u64 = 100;
const GRACE_MS: u64 = 50;
const FLUSH_N: usize = 100;

/// Batch commits completed since process start (exposed in /health).
static COMMITS: AtomicU64 = AtomicU64::new(0);

struct WriteJob {
    f: Box<dyn FnOnce(&Connection) -> Result<Box<dyn Any + Send>> + Send>,
    reply: oneshot::Sender<Result<Box<dyn Any + Send>>>,
}

async fn writer_loop(conn: Connection, mut rx: mpsc::UnboundedReceiver<WriteJob>) {
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        let started = Instant::now();
        // Drain what is already queued.
        while batch.len() < FLUSH_N {
            match rx.try_recv() {
                Ok(j) => batch.push(j),
                Err(_) => break,
            }
        }
        if batch.len() == 1 {
            // Possibly solo: wait GRACE_MS for the next write to arrive.
            // Without this, a steady 93 writes/s streams through as one
            // commit per write (each arrival finds an empty queue).
            tokio::time::sleep(Duration::from_millis(GRACE_MS)).await;
            while batch.len() < FLUSH_N {
                match rx.try_recv() {
                    Ok(j) => batch.push(j),
                    Err(_) => break,
                }
            }
        }
        if batch.len() > 1 {
            // Concurrent writes: wait out the 100 ms window so the burst
            // lands in one commit. A solo write skips this and commits now.
            while batch.len() < FLUSH_N {
                let remaining = Duration::from_millis(FLUSH_MS).saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                tokio::select! {
                    job = rx.recv() => match job {
                        Some(j) => batch.push(j),
                        None => break,
                    },
                    _ = tokio::time::sleep(remaining) => break,
                }
            }
        }
        for (reply, res) in apply_batch(&conn, batch) {
            let _ = reply.send(res);
        }
    }
}

/// One transaction for the whole batch, one commit. A failed statement
/// aborts the batch: ROLLBACK, every job in it gets an error (clients retry;
/// every write here is idempotent).
type Reply = oneshot::Sender<Result<Box<dyn Any + Send>>>;

fn apply_batch(conn: &Connection, batch: Vec<WriteJob>) -> Vec<(Reply, Result<Box<dyn Any + Send>>)> {
    let tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        Err(e) => {
            return batch
                .into_iter()
                .map(|j| (j.reply, Err(anyhow::anyhow!("batch begin: {e}"))))
                .collect()
        }
    };
    let mut out: Vec<_> = Vec::with_capacity(batch.len());
    let mut alive = true;
    for job in batch {
        if !alive {
            out.push((job.reply, Err(anyhow::anyhow!("batch aborted by an earlier write"))));
            continue;
        }
        match (job.f)(&tx) {
            Ok(v) => out.push((job.reply, Ok(v))),
            Err(e) => {
                alive = false;
                out.push((job.reply, Err(e)));
            }
        }
    }
    if alive {
        match tx.commit() {
            Ok(()) => {
                COMMITS.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                for (_, r) in out.iter_mut() {
                    *r = Err(anyhow::anyhow!("commit: {e}"));
                }
            }
        }
    } else {
        let _ = tx.rollback();
    }
    out
}

#[derive(Clone)]
pub struct Db {
    writer_tx: mpsc::UnboundedSender<WriteJob>,
    readers: Vec<Arc<Mutex<Connection>>>,
    next: Arc<AtomicU64>,
}

pub fn open(path: &str) -> Result<Db> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(5_000))?;
    // WAL: readers never block the writer (polls every 20 s vs pushes).
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(
        "-- Mirrors backend/alembic/versions (MariaDB -> SQLite types).
        CREATE TABLE IF NOT EXISTS groups (
            id TEXT PRIMARY KEY,
            share_code TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            group_token TEXT NOT NULL DEFAULT ''
        );
        CREATE UNIQUE INDEX IF NOT EXISTS ix_groups_share_code ON groups (share_code);
        CREATE TABLE IF NOT EXISTS operations (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            op_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            entity TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            action TEXT NOT NULL,
            payload TEXT NOT NULL,
            actor TEXT NOT NULL,
            lamport INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            received_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS ix_operations_op_id ON operations (op_id);
        CREATE INDEX IF NOT EXISTS ix_operations_group_id ON operations (group_id);
        CREATE INDEX IF NOT EXISTS ix_operations_group_seq ON operations (group_id, seq);
        CREATE TABLE IF NOT EXISTS push_subscriptions (
            endpoint TEXT PRIMARY KEY,
            p256dh TEXT NOT NULL,
            auth TEXT NOT NULL,
            device_id TEXT NOT NULL,
            group_ids TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS ix_push_subscriptions_device_id ON push_subscriptions (device_id);
        CREATE TABLE IF NOT EXISTS server_meta (
            id INTEGER PRIMARY KEY,
            generation TEXT NOT NULL
        );
        -- Monthly-active counter (option B): one row per
        -- (month, group). Inserted on the first authenticated group request
        -- of the month; the steady state is a single PK probe on a reader.
        CREATE TABLE IF NOT EXISTS mau_heartbeat (
            month TEXT NOT NULL,
            group_id TEXT NOT NULL,
            first_seen INTEGER NOT NULL,
            PRIMARY KEY (month, group_id)
        );
        -- Capacity ladder: donations fund user capacity in explicit steps
        -- (owner-editable, no redeploy). The row with at_eur = 0 is the base
        -- capacity the current infra already absorbs without any donation.
        CREATE TABLE IF NOT EXISTS capacity_tiers (
            at_eur REAL NOT NULL PRIMARY KEY,
            users INTEGER NOT NULL
        );",
    )?;
    // Seed the ladder once, and only when it is empty, so an owner who later
    // removes every tier is not silently re-seeded on the next start.
    let tiers_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM capacity_tiers", [], |r| r.get(0))
        .unwrap_or(0);
    if tiers_rows == 0 {
        conn.execute_batch(
            "INSERT INTO capacity_tiers (at_eur, users) VALUES (0, 80000), (12, 120000);",
        )?;
    }
    // Seed the server generation once at startup so /sync reads it on the
    // read-only pool instead of queueing a no-op write per request.
    conn.execute(
        "INSERT OR IGNORE INTO server_meta (id, generation) VALUES (1, ?1)",
        params![uuid::Uuid::new_v4().to_string()],
    )?;
    // Migration: pre-zero-trust databases have the groups table WITHOUT the
    // group_token column (CREATE TABLE IF NOT EXISTS is a no-op on it).
    let has_token_col: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('groups') WHERE name = 'group_token'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_token_col == 0 {
        conn.execute_batch("ALTER TABLE groups ADD COLUMN group_token TEXT NOT NULL DEFAULT ''")?;
    }
    // Migration: server_meta gains the donations-panel columns the same way
    // (idempotent per column).
    // capacity_users / capacity_donations are the old linear knobs (12 EUR
    // <-> 80 000 users); they are kept so an existing DB is not rebuilt, but
    // capacity_tiers above is what the API now reports.
    for (column, definition) in [
        ("capacity_users", "INTEGER NOT NULL DEFAULT 80000"),
        ("capacity_donations", "REAL NOT NULL DEFAULT 12"),
        ("donations", "REAL NOT NULL DEFAULT 0"),
        ("donations_goal", "REAL NOT NULL DEFAULT 50"),
        ("donations_month", "TEXT NOT NULL DEFAULT ''"),
    ] {
        let has: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('server_meta') WHERE name = ?1",
                params![column],
                |r| r.get(0),
            )
            .unwrap_or(1); // a fresh DB already has the column via schema
        if has == 0 {
            conn.execute_batch(&format!(
                "ALTER TABLE server_meta ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    // One-time backfill: a legacy group with token '' matches nothing, so mint
    // it a token; devices pick it up on their next re-register (403 recovery).
    let legacy_ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM groups WHERE group_token = ''")?;
        let ids: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
        ids
    };
    for id in legacy_ids {
        conn.execute(
            "UPDATE groups SET group_token = ?1 WHERE id = ?2",
            params![generate_group_token(), id],
        )?;
    }
    // Read-only pool: WAL serves these alongside the single writer.
    let readers: Vec<Arc<Mutex<Connection>>> = (0..READERS)
        .map(|_| {
            let r = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            r.busy_timeout(Duration::from_millis(5_000))?;
            Ok(Arc::new(Mutex::new(r)))
        })
        .collect::<Result<_>>()?;
    // The batcher task owns the writer connection for the process lifetime.
    let (writer_tx, writer_rx) = mpsc::unbounded_channel::<WriteJob>();
    tokio::runtime::Handle::current().spawn(writer_loop(conn, writer_rx));
    Ok(Db {
        writer_tx,
        readers,
        next: Arc::new(AtomicU64::new(0)),
    })
}

impl Db {
    /// Run `f` on a round-robin read-only slot. The slot's mutex guard is
    /// released on drop — a cancelled task never loses the connection.
    /// Batch commits completed since process start (/health).
    pub fn commit_count() -> u64 {
        COMMITS.load(Ordering::Relaxed)
    }

    async fn with_reader<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let slot = &self.readers[self.next.fetch_add(1, Ordering::Relaxed) as usize % READERS];
        let guard = slot.lock().await;
        f(&guard)
    }

    /// Queue `f` for the writer batcher (see module docs). The reply lands
    /// AFTER the batch's commit — never ACK a write before it is durable.
    async fn with_writer<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let job = WriteJob {
            f: Box::new(move |c| f(c).map(|v| Box::new(v) as Box<dyn Any + Send>)),
            reply: reply_tx,
        };
        self.writer_tx.send(job).map_err(|_| anyhow::anyhow!("writer queue closed"))?;
        let boxed = reply_rx.await.map_err(|_| anyhow::anyhow!("writer task gone"))??;
        boxed
            .downcast::<T>()
            .map_err(|_| anyhow::anyhow!("writer type mismatch"))
            .map(|b| *b)
    }

    /// Stable for one DB lifetime; a wiped DB gets a fresh generation.
    /// Seeded at open(), so the hot path is a read; the writer fallback
    /// covers databases created before the seed existed.
    pub async fn server_generation(&self) -> Result<String> {
        let row: Option<String> = self
            .with_reader(|conn| {
                Ok(conn
                    .query_row("SELECT generation FROM server_meta WHERE id = 1", [], |r| r.get(0))
                    .ok())
            })
            .await?;
        match row {
            Some(g) => Ok(g),
            None => self
                .with_writer(|conn| {
                    let g = uuid::Uuid::new_v4().to_string();
                    conn.execute(
                        "INSERT INTO server_meta (id, generation) VALUES (1, ?1)",
                        params![g],
                    )?;
                    Ok(g)
                })
                .await,
        }
    }

    pub async fn health(&self) -> bool {
        self.with_reader(|c| { c.execute_batch("SELECT 1")?; Ok(()) }).await.is_ok()
    }

    /// Record this group's presence for the current month (MAU heartbeat).
    /// Fast path: already counted this month -> ONE PK probe on a reader, no
    /// write at all (the fsync-free steady state the writer batcher protects).
    /// Slow path: first sight of the month -> one INSERT OR IGNORE through
    /// the batcher (OR IGNORE absorbs the race between two concurrent polls).
    pub async fn heartbeat(&self, group_id: &str) {
        let gid = group_id.to_string();
        let month = current_month();
        let seen: bool = self
            .with_reader(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM mau_heartbeat WHERE month = ?1 AND group_id = ?2",
                        params![month, &gid],
                        |r| r.get::<_, i64>(0),
                    )
                    .is_ok())
            })
            .await
            .unwrap_or(false);
        if seen {
            return;
        }
        let _ = self
            .with_writer(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO mau_heartbeat (month, group_id, first_seen) VALUES (?1, ?2, ?3)",
                    params![month, gid, now_ms()],
                )?;
                Ok(())
            })
            .await;
    }

    /// Distinct groups seen in the current month (the "utilisateurs" bar).
    pub async fn monthly_users(&self) -> Result<u64> {
        let month = current_month();
        self.with_reader(|conn| {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM mau_heartbeat WHERE month = ?1",
                params![month],
                |r| r.get(0),
            )?;
            Ok(n as u64)
        })
        .await
    }

    /// (donations, donations_goal, donations_month) from the single
    /// server_meta row. donations_goal is a legacy fallback for clients that
    /// do not know the ladder yet.
    pub async fn stats_meta(&self) -> Result<(f64, f64, String)> {
        self.with_reader(|conn| {
            let (d, dg, dm): (f64, f64, String) = conn.query_row(
                "SELECT donations, donations_goal, donations_month FROM server_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            Ok((d, dg, dm))
        })
        .await
    }

    /// The capacity ladder, ordered by amount. Empty is possible (owner
    /// cleared it) and means "no capacity claim".
    pub async fn capacity_tiers(&self) -> Result<Vec<(f64, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT at_eur, users FROM capacity_tiers ORDER BY at_eur")?;
            let rows: Vec<(f64, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Admin: replace the whole ladder. Runs inside the writer batcher's open
    /// transaction (plain statements, no BEGIN/COMMIT here), so a failed
    /// statement rolls the swap back and the previous ladder stays intact.
    pub async fn replace_capacity_tiers(&self, tiers: &[(f64, i64)]) -> Result<()> {
        let tiers: Vec<(f64, i64)> = tiers.to_vec();
        self.with_writer(move |conn| {
            conn.execute("DELETE FROM capacity_tiers", [])?;
            let mut ins = conn.prepare("INSERT INTO capacity_tiers (at_eur, users) VALUES (?1, ?2)")?;
            for (at, users) in &tiers {
                ins.execute(params![at, users])?;
            }
            Ok(())
        })
        .await
    }

    /// Admin: set the month's donation total (manual, owner-maintained).
    pub async fn set_donations(&self, amount: f64, month: &str) -> Result<()> {
        let month = month.to_string();
        self.with_writer(move |conn| {
            conn.execute(
                "UPDATE server_meta SET donations = ?1, donations_month = ?2 WHERE id = 1",
                params![amount, month],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_group(&self, id: &str) -> Result<Option<Group>> {
        self.with_reader(|conn| self.group_from_row(conn, "SELECT id, share_code, group_token FROM groups WHERE id = ?1", params![id])).await
    }

    /// Get group by ID and verify its group_token matches.
    /// Returns Some(group) if the group exists AND the token matches.
    /// Returns None if the group doesn't exist.
    /// Returns Err if there's a query error.
    pub async fn verify_group_token(&self, id: &str, token: &str) -> Result<Option<Group>> {
        let id = id.to_string();
        let token = token.to_string();
        self.with_reader(move |conn| {
            match conn.query_row(
                "SELECT id, share_code, group_token FROM groups WHERE id = ?1",
                params![id],
                |r| Ok(Group { id: r.get(0)?, share_code: r.get(1)?, group_token: r.get(2)? }),
            ) {
                Ok(g) if g.group_token == token => Ok(Some(g)),
                Ok(_g) => Ok(None), // group exists but token doesn't match
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("query error: {e}")),
            }
        }).await
    }

    fn group_from_row(&self, conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Option<Group>> {
        Ok(conn.query_row(sql, params, |r| {
            Ok(Group { id: r.get(0)?, share_code: r.get(1)?, group_token: r.get(2)? })
        }).ok())
    }

    /// Idempotent register; retry on the astronomically unlikely code collision.
    pub async fn register_group(&self, id: &str) -> Result<Group> {
        if let Some(g) = self.get_group(id).await? {
            return Ok(g);
        }
        let id = id.to_string();
        self.with_writer(move |conn| {
            for _ in 0..10 {
                let code = generate_code();
                let taken: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM groups WHERE share_code = ?1",
                    params![code],
                    |r| r.get(0),
                )?;
                if taken == 0 {
                    let token = generate_group_token();
                    conn.execute(
                        "INSERT INTO groups (id, share_code, created_at, group_token) VALUES (?1, ?2, ?3, ?4)",
                        params![id, code, now_ms(), token],
                    )?;
                    return Ok(Group { id, share_code: code, group_token: token });
                }
            }
            anyhow::bail!("Could not allocate a unique share code")
        }).await
    }

    /// Share codes are case-insensitive on resolve (Python does .upper()).
    pub async fn resolve_code(&self, code: &str) -> Result<Option<Group>> {
        self.with_reader(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, share_code, group_token FROM groups WHERE share_code = ?1",
                    params![code.to_uppercase()],
                    |r| Ok(Group { id: r.get(0)?, share_code: r.get(1)?, group_token: r.get(2)? }),
                )
                .ok())
        }).await
    }

    fn max_cursor(conn: &Connection, group_id: &str) -> Result<i64> {
        let v: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM operations WHERE group_id = ?1",
            params![group_id],
            |r| r.get(0),
        )?;
        Ok(v.unwrap_or(0))
    }

    /// Rows stored for one group (tombstones included) — the number the
    /// per-group storage ceiling is compared against. Called once per group per
    /// process (main::assert_group_capacity), not on every write.
    pub async fn count_ops(&self, group_id: &str) -> Result<i64> {
        let gid = group_id.to_string();
        self.with_reader(move |conn| Ok(conn.query_row(
            "SELECT COUNT(*) FROM operations WHERE group_id = ?1",
            params![gid],
            |r| r.get(0),
        )?))
        .await
    }

    /// Activité serveur d'un groupe : la plus récente entre sa création, la
    /// dernière op reçue et le dernier heartbeat mensuel (voir `stale_groups`).
    pub async fn stale_groups(&self, cutoff_ms: i64) -> Result<Vec<Activity>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT g.id, g.share_code, g.created_at,
                        (SELECT COALESCE(MAX(received_at), 0) FROM operations WHERE group_id = g.id),
                        (SELECT COALESCE(MAX(first_seen), 0) FROM mau_heartbeat WHERE group_id = g.id),
                        (SELECT COUNT(*) FROM operations WHERE group_id = g.id)
                 FROM groups g",
            )?;
            let mut out: Vec<Activity> = Vec::new();
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?
                        .max(r.get::<_, i64>(3)?)
                        .max(r.get::<_, i64>(4)?),
                    r.get::<_, i64>(5)?,
                ))
            })? {
                let (id, share_code, last, ops) = row?;
                if last < cutoff_ms {
                    out.push(Activity { group_id: id, share_code, last_activity_ms: last, ops });
                }
            }
            Ok(out)
        })
        .await
    }

    /// Supprime un groupe et ce qui accroche : son journal d'ops, ses heartbeats,
    /// et sa mention dans les abonnements push (un abonnement qui ne pointait que
    /// sur lui est retire, un abonnement partage avec un groupe vivant est reecrit
    /// plutot que coupe).
    ///
    /// Les tombstones d'un groupe VIVANT ne sont jamais purgees : `fold.ts` pose
    /// « DELETE IS TERMINAL », retirer une suppression ferait revivre la depense
    /// chez les appareils qui tirent plus tard. Purger le groupe entier est sur :
    /// un appareil qui revient dessus le re-enregistre (404 -> re-register) et
    /// re-seme depuis sa copie locale.
    ///
    /// Retourne (ops supprimees, abonnements supprimes, abonnements reecrits).
    pub async fn purge_group(&self, group_id: &str) -> Result<(i64, i64, i64)> {
        let gid = group_id.to_string();
        self.with_writer(move |conn| {
            let ops = conn.execute("DELETE FROM operations WHERE group_id = ?1", params![gid])? as i64;
            conn.execute("DELETE FROM mau_heartbeat WHERE group_id = ?1", params![gid])?;
            conn.execute("DELETE FROM groups WHERE id = ?1", params![gid])?;

            let affected: Vec<String> = {
                let mut stmt = conn.prepare("SELECT endpoint FROM push_subscriptions WHERE group_ids LIKE '%' || ?1 || '%' ")?;
                let mut v = Vec::new();
                for row in stmt.query_map(params![gid], |r| r.get::<_, String>(0))? {
                    v.push(row?);
                }
                v
            };
            let mut removed = 0i64;
            let mut rewritten = 0i64;
            for endpoint in affected {
                let raw: String = conn.query_row(
                    "SELECT group_ids FROM push_subscriptions WHERE endpoint = ?1",
                    params![endpoint],
                    |r| r.get(0),
                )?;
                let list: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
                let keep: Vec<String> = list.into_iter().filter(|g| g != &gid).collect();
                if keep.is_empty() {
                    conn.execute("DELETE FROM push_subscriptions WHERE endpoint = ?1", params![endpoint])?;
                    removed += 1;
                } else {
                    conn.execute(
                        "UPDATE push_subscriptions SET group_ids = ?2 WHERE endpoint = ?1",
                        params![endpoint, serde_json::to_string(&keep)?],
                    )?;
                    rewritten += 1;
                }
            }
            Ok((ops, removed, rewritten))
        })
        .await
    }

    /// Test only: rendre l'activite d'un groupe ancienne, pour pouvoir tester la
    /// purge sans attendre un an.
    #[cfg(test)]
    pub async fn backdate_group_activity(&self, group_id: &str, ms: i64) -> Result<()> {
        let gid = group_id.to_string();
        self.with_writer(move |conn| {
            conn.execute("UPDATE groups SET created_at = ?2 WHERE id = ?1", params![gid, ms])?;
            conn.execute("UPDATE operations SET received_at = ?2 WHERE group_id = ?1", params![gid, ms])?;
            conn.execute("UPDATE mau_heartbeat SET first_seen = ?2 WHERE group_id = ?1", params![gid, ms])?;
            Ok(())
        })
        .await
    }

    /// Store incoming ops idempotently (dedup by op_id, incl. within-batch).
    /// Returns (accepted ops, current max cursor). Never mutates existing rows.
    pub async fn push_ops(&self, group_id: &str, ops: &[OperationWire]) -> Result<(Vec<OperationWire>, i64)> {
        let group_id = group_id.to_string();
        let ops = ops.to_vec();
        self.with_writer(move |conn| Self::push_into(conn, &group_id, &ops)).await
    }

    /// Store incoming ops idempotently (dedup by op_id, incl. within-batch).
    /// Runs inside the writer batcher's open transaction — plain statements,
    /// no BEGIN/COMMIT here. Returns (accepted ops, current max cursor).
    fn push_into(conn: &Connection, group_id: &str, ops: &[OperationWire]) -> Result<(Vec<OperationWire>, i64)> {
        if ops.is_empty() {
            return Ok((Vec::new(), Self::max_cursor(conn, group_id)?));
        }
        // Existing op_ids among the incoming batch.
        let mut existing: std::collections::HashSet<&str> = std::collections::HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT op_id FROM operations WHERE op_id = ?1")?;
            for o in ops {
                let exists: bool = stmt
                    .query_row(params![o.op_id], |r| r.get::<_, Option<String>>(0))
                    .map(|v| v.is_some())
                    .unwrap_or(false);
                if exists {
                    existing.insert(&o.op_id);
                }
            }
        }
        let mut ins = conn.prepare(
            "INSERT INTO operations (op_id, group_id, entity, entity_id, action, payload, actor, lamport, created_at, received_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut accepted: Vec<OperationWire> = Vec::new();
        for o in ops {
            if existing.contains(o.op_id.as_str()) {
                continue; // duplicate: server append-only, no overwrite
            }
            ins.execute(params![
                o.op_id,
                group_id,
                o.entity,
                o.entity_id,
                o.action,
                serde_json::to_string(&o.payload)?,
                o.actor,
                o.lamport as i64,
                o.created_at as i64,
                now_ms(),
            ])?;
            existing.insert(&o.op_id); // guard against duplicates within one request
            accepted.push(o.clone());
        }
        drop(ins); // end the borrow before the next statement
        Ok((accepted, Self::max_cursor(conn, group_id)?))
    }

    /// Ops with seq > since in seq order. Empty result returns the REAL max
    /// cursor (a client whose cursor is ahead of the server — DB restored from
    /// an older backup — sees cursor < since and knows to reset and re-sync).
    pub async fn pull_ops(&self, group_id: &str, since: i64) -> Result<(Vec<OperationWire>, i64)> {
        self.with_reader(|conn| Self::pull_from(conn, group_id, since)).await
    }

    fn pull_from(conn: &Connection, group_id: &str, since: i64) -> Result<(Vec<OperationWire>, i64)> {
        let mut stmt = conn.prepare(
            "SELECT seq, op_id, group_id, entity, entity_id, action, payload, actor, lamport, created_at
             FROM operations WHERE group_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let it = stmt
            .query_map(params![group_id, since], |r| {
                let payload: String = r.get(6)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    OperationWire {
                        op_id: r.get(1)?,
                        group_id: r.get(2)?,
                        entity: r.get(3)?,
                        entity_id: r.get(4)?,
                        action: r.get(5)?,
                        payload: serde_json::from_str(&payload)
                            .unwrap_or_else(|_| serde_json::Value::Object(Default::default())),
                        actor: r.get(7)?,
                        lamport: r.get::<_, i64>(8)? as u64,
                        created_at: r.get::<_, i64>(9)? as u64,
                    },
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        // Window is a suffix in seq order: cursor = last row's seq, or the
        // group's real max when the window is empty (self-heal signal).
        let cursor = match it.last().map(|(s, _)| *s) {
            Some(s) => s,
            None => Self::max_cursor(&conn, group_id)?,
        };
        Ok((it.into_iter().map(|(_, w)| w).collect(), cursor))
    }

    /// Push + pull in ONE round trip (one client round trip): applies `ops`
    /// idempotently, then returns (accepted ops, everything with seq >
    /// `since`, cursor) — the accepted ops come back too, so the caller can
    /// drive the notification fan-out exactly like a plain push. Atomic: a
    /// concurrent push cannot slip in between our insert and our read (a torn
    /// window would hand a client a cursor that skips rows).
    /// Steady-state syncs mostly carry no ops — that path is a pure pull and
    /// runs on a read-pool slot instead of the writer.
    pub async fn sync_ops(
        &self,
        group_id: &str,
        ops: &[OperationWire],
        since: i64,
    ) -> Result<(Vec<OperationWire>, Vec<OperationWire>, i64)> {
        if ops.is_empty() {
            let (rows, cursor) = self.with_reader(|conn| Self::pull_from(conn, group_id, since)).await?;
            return Ok((Vec::new(), rows, cursor));
        }
        let group_id = group_id.to_string();
        let ops = ops.to_vec();
        self.with_writer(move |conn| {
            let (accepted, _) = Self::push_into(conn, &group_id, &ops)?;
            let (rows, cursor) = Self::pull_from(conn, &group_id, since)?;
            Ok((accepted, rows, cursor))
        }).await
    }

    pub async fn upsert_sub(&self, s: &Sub) -> Result<()> {
        let s = s.clone();
        self.with_writer(move |conn| {
            conn.execute(
                "INSERT INTO push_subscriptions (endpoint, p256dh, auth, device_id, group_ids, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(endpoint) DO UPDATE SET p256dh=?2, auth=?3, device_id=?4, group_ids=?5, updated_at=?6",
                params![
                    s.endpoint,
                    s.p256dh,
                    s.auth,
                    s.device_id,
                    serde_json::to_string(&s.group_ids)?,
                    now_ms()
                ],
            )?;
            Ok(())
        }).await
    }

    pub async fn delete_sub(&self, endpoint: &str) -> Result<()> {
        let endpoint = endpoint.to_string();
        self.with_writer(move |conn| {
            conn.execute("DELETE FROM push_subscriptions WHERE endpoint = ?1", params![endpoint])?;
            Ok(())
        }).await
    }

    pub async fn list_subs(&self) -> Result<Vec<Sub>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT endpoint, p256dh, auth, device_id, group_ids FROM push_subscriptions",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let g: String = r.get(4)?;
                    Ok(Sub {
                        endpoint: r.get(0)?,
                        p256dh: r.get(1)?,
                        auth: r.get(2)?,
                        device_id: r.get(3)?,
                        group_ids: serde_json::from_str(&g).unwrap_or_default(),
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }).await
    }

    /// Latest known payload field in fold order (lamport desc, op_id desc) —
    /// matches the client fold exactly, never server arrival order.
    pub async fn latest_field(
        &self,
        group_id: &str,
        entity: &str,
        field: &str,
        entity_id: Option<&str>,
    ) -> Result<Option<String>> {
        self.with_reader(|conn| {
            let sql = match entity_id {
                Some(_) => "SELECT payload FROM operations WHERE group_id=?1 AND entity=?2 AND entity_id=?3 ORDER BY lamport DESC, op_id DESC",
                None => "SELECT payload FROM operations WHERE group_id=?1 AND entity=?2 ORDER BY lamport DESC, op_id DESC",
            };
            let mut stmt = conn.prepare(sql)?;
            let rows: Vec<String> = if let Some(eid) = entity_id {
                stmt.query_map(params![group_id, entity, eid], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                stmt.query_map(params![group_id, entity], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for payload in rows {
                if let Some(v) = serde_json::from_str::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|p| p.get(field).cloned())
                {
                    if v != serde_json::Value::Null {
                        let s = match &v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        if !s.is_empty() {
                            return Ok(Some(s));
                        }
                    }
                }
            }
            Ok(None)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_to_ym_matches_known_dates() {
        assert_eq!(days_to_ym(0), (1970, 1)); // 1970-01-01
        assert_eq!(days_to_ym(19_723), (2024, 1)); // 2024-01-01
        assert_eq!(days_to_ym(19_782), (2024, 2)); // 2024-02-29 (leap day)
        assert_eq!(days_to_ym(20_454), (2026, 1)); // 2026-01-01
        assert_eq!(days_to_ym(20_635), (2026, 7)); // 2026-07-01
        // Year boundary lands on the new year's month, not December's.
        assert_eq!(days_to_ym(20_453), (2025, 12)); // 2025-12-31
    }

    #[test]
    fn current_month_has_expected_shape() {
        let m = current_month();
        assert_eq!(m.len(), 7, "'YYYY-MM'");
        assert!(m.as_bytes()[4] == b'-', "dash at position 4");
        let y: i64 = m[..4].parse().unwrap();
        assert!(y >= 2024, "sanity: {m}");
    }

    #[tokio::test]
    async fn heartbeat_counts_each_group_once_per_month() {
        let p = tmp_path("heartbeat");
        let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.heartbeat("gA").await;
        db.heartbeat("gA").await; // duplicate: no second row
        db.heartbeat("gB").await;
        assert_eq!(db.monthly_users().await.unwrap(), 2);
        let (d, dg, dm) = db.stats_meta().await.unwrap();
        assert_eq!((d, dg, dm), (0.0, 50.0, String::new()));
        db.set_donations(12.5, "2026-07").await.unwrap();
        let (d, _, dm) = db.stats_meta().await.unwrap();
        assert_eq!(d, 12.5);
        assert_eq!(dm, "2026-07");
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn capacity_ladder_is_seeded_and_replacable() {
        let p = tmp_path("ladder");
        let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        // Default ladder: base capacity without any donation, then 12 EUR.
        assert_eq!(
            db.capacity_tiers().await.unwrap(),
            vec![(0.0, 80000), (12.0, 120000)]
        );
        db.replace_capacity_tiers(&[(0.0, 80000), (12.0, 120000), (30.0, 200000)])
            .await
            .unwrap();
        assert_eq!(
            db.capacity_tiers().await.unwrap(),
            vec![(0.0, 80000), (12.0, 120000), (30.0, 200000)]
        );
        // A second call replaces, it does not append.
        db.replace_capacity_tiers(&[(0.0, 90000)]).await.unwrap();
        assert_eq!(db.capacity_tiers().await.unwrap(), vec![(0.0, 90000)]);
        let _ = std::fs::remove_file(&p);
    }

    fn op(op_id: &str, lamport: u64) -> OperationWire {
        OperationWire {
            op_id: op_id.into(),
            group_id: "g1".into(),
            entity: "expense".into(),
            entity_id: "e1".into(),
            action: "create".into(),
            payload: serde_json::json!({"amountCents": 100}),
            actor: "devA".into(),
            lamport,
            created_at: 1_700_000_000_000 + lamport,
        }
    }

    fn tmp_path(tag: &str) -> String {
        format!("/tmp/ardoise-dbtest-{}-{}.db", std::process::id(), tag)
    }

    #[tokio::test]
    async fn migrates_legacy_db_without_group_token() {
        let p = tmp_path("legacy");
        let _ = std::fs::remove_file(&p);
        // Pre-zero-trust schema: groups WITHOUT the group_token column.
        {
            let conn = rusqlite::Connection::open(&p).unwrap();
            conn.execute_batch(
                "CREATE TABLE groups (id TEXT PRIMARY KEY, share_code TEXT NOT NULL, created_at INTEGER NOT NULL);\n\
                 INSERT INTO groups (id, share_code, created_at) VALUES ('legacy-g', 'ABCD1234', 1);",
            )
            .unwrap();
        }
        let db = open(&p).unwrap();
        let g = db
            .get_group("legacy-g")
            .await
            .unwrap()
            .expect("legacy group survives migration");
        assert!(g.group_token.starts_with("sk_g_"), "legacy group gets a backfilled token");
        let fresh = db.register_group("fresh-g").await.unwrap();
        assert_ne!(fresh.group_token, g.group_token, "each group has its own token");
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn register_is_idempotent_and_resolve_case_insensitive() {
        let p = tmp_path("reg"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        let g1 = db.register_group("g1").await.unwrap();
        let g2 = db.register_group("g1").await.unwrap();
        assert_eq!(g1.share_code, g2.share_code);
        assert!(db.resolve_code(&g1.share_code).await.unwrap().is_some());
        assert!(db.resolve_code(&g1.share_code.to_lowercase()).await.unwrap().is_some());
        assert!(db.resolve_code("ZZZZZZZZ").await.unwrap().is_none());
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn push_is_idempotent_and_cursor_advances() {
        let p = tmp_path("push"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("g1").await.unwrap();
        let (a1, c1) = db.push_ops("g1", &[op("o1", 1), op("o2", 2)]).await.unwrap();
        assert_eq!((a1.len(), c1), (2, 2));
        // duplicates: same call again + duplicate inside one batch
        let (a2, c2) = db.push_ops("g1", &[op("o1", 1), op("o2", 2)]).await.unwrap();
        assert_eq!((a2.len(), c2), (0, 2));
        let (a3, c3) = db.push_ops("g1", &[op("o2", 2), op("o3", 3), op("o3", 3)]).await.unwrap();
        assert_eq!(a3.len(), 1);
        assert_eq!(c3, 3);
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn pull_orders_by_seq_and_auto_heals_ahead_cursor() {
        let p = tmp_path("pull"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("g1").await.unwrap();
        db.push_ops("g1", &[op("o1", 1), op("o2", 2), op("o3", 3)]).await.unwrap();
        let (rows, cursor) = db.pull_ops("g1", 0).await.unwrap();
        assert_eq!(cursor, 3);
        assert_eq!(rows.iter().map(|r| r.op_id.clone()).collect::<Vec<_>>(), vec!["o1", "o2", "o3"]);
        let (rows2, cursor2) = db.pull_ops("g1", 2).await.unwrap();
        assert_eq!((rows2.len(), cursor2), (1, 3));
        // Client cursor ahead of the server (DB restored from an older
        // backup): empty rows, REAL max cursor — the client resets.
        let (rows3, cursor3) = db.pull_ops("g1", 99).await.unwrap();
        assert_eq!((rows3.len(), cursor3), (0, 3));
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn sync_ops_is_push_then_pull_in_one_call() {
        let p = tmp_path("sync"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("g1").await.unwrap();
        // Push one op and see it back in the same call.
        let (acc, rows, cursor) = db.sync_ops("g1", &[op("s1", 1)], 0).await.unwrap();
        assert_eq!((acc.len(), rows.iter().map(|r| r.op_id.as_str()).collect::<Vec<_>>(), cursor), (1, vec!["s1"], 1));
        // s1 duplicate + new s2: one accepted, window since=1 returns only s2.
        let (acc2, rows2, cursor2) = db.sync_ops("g1", &[op("s1", 1), op("s2", 2)], 1).await.unwrap();
        assert_eq!((acc2.iter().map(|r| r.op_id.as_str()).collect::<Vec<_>>(), rows2.iter().map(|r| r.op_id.as_str()).collect::<Vec<_>>(), cursor2), (vec!["s2"], vec!["s2"], 2));
        // Empty ops = pure pull.
        let (acc3, rows3, cursor3) = db.sync_ops("g1", &[], 2).await.unwrap();
        assert_eq!((acc3.len(), rows3.len(), cursor3), (0, 0, 2));
        let _ = std::fs::remove_file(&p);
    }

    /// count_ops is the input of the storage ceiling: rows per group, duplicates
    /// never double-counted, unknown group = 0.
    #[tokio::test]
    async fn count_ops_counts_stored_rows_per_group_only() {
        let p = tmp_path("countops"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("g1").await.unwrap();
        db.register_group("g2").await.unwrap();
        assert_eq!(db.count_ops("g1").await.unwrap(), 0);
        db.push_ops("g1", &[op("c1", 1), op("c2", 2)]).await.unwrap();
        db.push_ops("g2", &[op("c3", 3)]).await.unwrap();
        db.push_ops("g1", &[op("c1", 1)]).await.unwrap(); // idempotent re-push
        assert_eq!(db.count_ops("g1").await.unwrap(), 2);
        assert_eq!(db.count_ops("g2").await.unwrap(), 1);
        assert_eq!(db.count_ops("groupe-inconnu").await.unwrap(), 0);
        let _ = std::fs::remove_file(&p);
    }

    const YEAR_MS: i64 = 365 * 86_400_000;

    #[tokio::test]
    async fn stale_groups_are_only_those_without_any_activity_since_the_cutoff() {
        let p = tmp_path("stale"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("fresh").await.unwrap();
        db.register_group("ancient").await.unwrap();
        db.push_ops("fresh", &[op("f1", 1)]).await.unwrap();
        db.push_ops("ancient", &[op("a1", 1)]).await.unwrap();
        db.backdate_group_activity("ancient", now_ms() - 2 * YEAR_MS).await.unwrap();

        let stale = db.stale_groups(now_ms() - YEAR_MS).await.unwrap();
        assert_eq!(
            stale.iter().map(|a| a.group_id.as_str()).collect::<Vec<_>>(),
            vec!["ancient"],
            "un groupe actif ne doit pas etre candidate a la purge"
        );
        assert_eq!(stale[0].ops, 1);
        let _ = std::fs::remove_file(&p);
    }

    /// Un groupe qu'on ecoute (heartbeat) mais ou on n'ecrit pas reste vivant.
    #[tokio::test]
    async fn a_listened_to_group_is_not_stale_even_with_no_writes() {
        let p = tmp_path("stale-heartbeat"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("watched").await.unwrap();
        db.backdate_group_activity("watched", now_ms() - 2 * YEAR_MS).await.unwrap();
        assert_eq!(db.stale_groups(now_ms() - YEAR_MS).await.unwrap().len(), 1);

        db.heartbeat("watched").await; // une requete authentiee ce mois-ci
        assert_eq!(db.stale_groups(now_ms() - YEAR_MS).await.unwrap().len(), 0, "heartbeat ignore comme activite");
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn purge_group_removes_its_log_heartbeats_and_subscription_mentions() {
        let p = tmp_path("purge"); let _ = std::fs::remove_file(&p);
        let db = open(&p).unwrap();
        db.register_group("g1").await.unwrap();
        db.register_group("g2").await.unwrap();
        db.push_ops("g1", &[op("p1", 1), op("p2", 2)]).await.unwrap();
        db.push_ops("g2", &[op("p3", 3)]).await.unwrap();
        db.heartbeat("g1").await;
        db.heartbeat("g2").await;
        db.upsert_sub(&Sub {
            endpoint: "https://push/a".into(),
            p256dh: "k".into(),
            auth: "k".into(),
            device_id: "d1".into(),
            group_ids: vec!["g1".into()],
        })
        .await
        .unwrap();
        db.upsert_sub(&Sub {
            endpoint: "https://push/b".into(),
            p256dh: "k".into(),
            auth: "k".into(),
            device_id: "d2".into(),
            group_ids: vec!["g1".into(), "g2".into()],
        })
        .await
        .unwrap();

        let (ops, removed, rewritten) = db.purge_group("g1").await.unwrap();
        assert_eq!((ops, removed, rewritten), (2, 1, 1));
        assert!(db.get_group("g1").await.unwrap().is_none(), "le groupe est parti");
        assert_eq!(db.count_ops("g1").await.unwrap(), 0);
        assert_eq!(db.count_ops("g2").await.unwrap(), 1, "le voisin n'est pas touche");
        assert!(db.get_group("g2").await.unwrap().is_some());

        let subs = db.list_subs().await.unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].endpoint, "https://push/b");
        assert_eq!(subs[0].group_ids, vec!["g2".to_string()], "l'abonnement partage devait etre reecrit, pas coupe");
        let _ = std::fs::remove_file(&p);
    }
}
