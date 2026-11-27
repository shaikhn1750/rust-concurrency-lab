//! Our own Postgres client (replaces sqlx): only what this API needs.
//!
//! - Connects once per connection: startup message, password auth (SCRAM-SHA-256 or cleartext; trust
//!   needs nothing), then `Parse` of the five statements of SPEC.md, by name. The SQL text is the same
//!   as the sqlx version runs.
//! - One tokio task owns each connection. Requests send it a [`Query`] over a channel and await the reply.
//!   The task takes everything queued (up to [`MAX_BATCH`]) and writes it all in **one write**:
//!   - **Reads** (feed, post, health) as `Bind`/`Execute` pairs under **one `Sync`** for the whole group
//!     (`DB_READ_SYNC=batch`, default). Postgres runs them back to back in one implicit transaction,
//!     flushes its output in big chunks and sends one `ReadyForQuery`; each query's reply ends at its
//!     `CommandComplete`. Under READ COMMITTED every statement still takes its own snapshot, so each
//!     read sees the latest committed data. If one read fails, Postgres skips the rest of the group
//!     until the `Sync`: the failed one gets its error and the skipped ones are queued again (reading
//!     twice is harmless). `DB_READ_SYNC=each` gives every read its own `Sync` (for A/B runs).
//!   - **Writes** (create, like) under **one `Sync` too: group commit** (`DB_WRITE_SYNC=group`, default).
//!     All `Execute`s before one `Sync` run in one implicit transaction, so the whole group is committed
//!     with **one** WAL flush, and every write's reply is returned only after the group's
//!     `ReadyForQuery` confirms the commit (status idle, not failed). If one write fails (e.g. the 23503
//!     of a like on a missing post), Postgres rolls the whole group back: that write gets its error and
//!     the others, none of them committed, are sent again in the next group. Deadlock/serialization
//!     failures (SQLSTATE class 40) retry the whole group (up to [`MAX_ATTEMPTS`]).
//!     `DB_WRITE_SYNC=each` commits every write on its own (for A/B runs).
//! - Writes can get their own connections (`DB_WRITE_CONNS`, default 0 = share the read connections).
//!   Fewer write lanes means bigger groups and reads never wait behind a commit's flush, but locally it
//!   measured worse (more Postgres processes competing, writes queued behind each lane's commit).
//! - Parameters and results use the binary format: an `int8` is 8 bytes, a `timestamptz` is
//!   microseconds since 2000-01-01, text is its UTF-8 bytes. Rows come back as raw bytes ([`Reply`]),
//!   so callers copy column bytes straight into the JSON response.
//!
//! Pool size: `DB_CONNS` (default 16, see main.rs).

use std::{
    io,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Semaphore, mpsc, oneshot},
};

use crate::posts::{CREATE_SQL, FEED_SIZE, FEED_SQL, LIKE_SQL, POST_BY_ID_SQL};

const OID_INT8: u32 = 20;
const OID_TEXT: u32 = 25;
/// A write whose group hits a deadlock/serialization failure (SQLSTATE class 40) more often than this
/// fails. Rollbacks caused by another write's error (e.g. a like on a missing post) don't count.
const MAX_ATTEMPTS: u8 = 5;
/// Most queries sent in one write. Their replies (a feed is ~5 KB) must not outgrow what the
/// sockets buffer while we're still writing; requests are small, so 64 is far from that.
const MAX_BATCH: usize = 64;

/// Prepared statements: (name, SQL, parameter types).
const STATEMENTS: [(&str, &str, &[u32]); 5] = [
    ("feed", FEED_SQL, &[OID_INT8]),
    ("post", POST_BY_ID_SQL, &[OID_INT8]),
    ("create", CREATE_SQL, &[OID_INT8, OID_TEXT]),
    ("like", LIKE_SQL, &[OID_INT8, OID_INT8]),
    ("health", "SELECT 1", &[]),
];

/// The five things the API asks Postgres.
pub enum Query {
    Feed,
    Post(i64),
    Create { user: i64, body: String },
    Like { user: i64, post: i64 },
    Health,
    /// Tests only: run a named statement the test prepared itself (as a read).
    #[cfg(test)]
    Named(&'static str),
}

impl Query {
    /// Reads can share one `Sync` (and be retried); writes get their own.
    fn is_read(&self) -> bool {
        #[cfg(test)]
        if matches!(self, Query::Named(_)) {
            return true;
        }
        matches!(self, Query::Feed | Query::Post(_) | Query::Health)
    }
}

/// Counters for `DB_STATS=1`: how much each round trip and each `Sync` carries.
static ROUND_TRIPS: AtomicU64 = AtomicU64::new(0);
static QUERIES: AtomicU64 = AtomicU64::new(0);
static SYNCS: AtomicU64 = AtomicU64::new(0);
static WRITES: AtomicU64 = AtomicU64::new(0);
static COMMITS: AtomicU64 = AtomicU64::new(0);
/// Tests only: the most batches one connection had in flight at once.
#[cfg(test)]
static PEAK_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Log queries per round trip and per `Sync` every 10 s (only with `DB_STATS=1`).
pub fn spawn_stats_logger() {
    tokio::spawn(async {
        let load = || {
            [&ROUND_TRIPS, &QUERIES, &SYNCS, &WRITES, &COMMITS].map(|c| c.load(Ordering::Relaxed))
        };
        let mut last = load();
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let now = load();
            let [rt, q, sy, w, c] = [0, 1, 2, 3, 4].map(|i| now[i] - last[i]);
            if rt > 0 {
                println!(
                    "[db] {:.0} queries/s, {:.1} queries per round trip, {:.1} queries per Sync, {:.0} writes/s, {:.1} writes per commit",
                    q as f64 / 10.0,
                    q as f64 / rt as f64,
                    q as f64 / sy.max(1) as f64,
                    w as f64 / 10.0,
                    w as f64 / c.max(1) as f64
                );
            }
            last = now;
        }
    });
}

/// A query's result: the raw `DataRow` bodies, back to back, and the row count from `CommandComplete`.
#[derive(Default)]
pub struct Reply {
    pub rows: Vec<u8>,
    pub nrows: usize,
    /// Rows affected / returned, from the `CommandComplete` tag (e.g. `INSERT 0 1` -> 1).
    pub affected: u64,
}

/// A Postgres error (`code` is the SQLSTATE) or a connection problem (`code` is empty).
#[derive(Debug)]
pub struct DbError {
    pub code: String,
    pub message: String,
}

impl DbError {
    fn conn(message: impl Into<String>) -> DbError {
        DbError { code: String::new(), message: message.into() }
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code.is_empty() { write!(f, "{}", self.message) } else { write!(f, "{} ({})", self.message, self.code) }
    }
}

// ---------------------------------------------------------------------------------------------
// Reading rows

/// Walks the columns of the rows in a [`Reply`].
pub struct Rows<'a> {
    buf: &'a [u8],
}

impl<'a> Rows<'a> {
    pub fn new(reply: &'a Reply) -> Rows<'a> {
        Rows { buf: &reply.rows }
    }

    /// Start the next row; returns its column count, or `None` when there are no more rows.
    pub fn next_row(&mut self) -> Option<usize> {
        if self.buf.len() < 2 {
            return None;
        }
        let n = i16::from_be_bytes([self.buf[0], self.buf[1]]) as usize;
        self.buf = &self.buf[2..];
        Some(n)
    }

    /// The next column's bytes (`None` for SQL NULL).
    pub fn col(&mut self) -> Option<&'a [u8]> {
        let len = i32::from_be_bytes(self.buf[..4].try_into().unwrap());
        self.buf = &self.buf[4..];
        if len < 0 {
            return None;
        }
        let (v, rest) = self.buf.split_at(len as usize);
        self.buf = rest;
        Some(v)
    }

    pub fn int(&mut self) -> i64 {
        match self.col() {
            Some(b) if b.len() == 8 => i64::from_be_bytes(b.try_into().unwrap()),
            Some(b) if b.len() == 4 => i32::from_be_bytes(b.try_into().unwrap()) as i64,
            _ => 0,
        }
    }

    pub fn bytes(&mut self) -> &'a [u8] {
        self.col().unwrap_or(b"")
    }
}

// ---------------------------------------------------------------------------------------------
// The pool: N connection tasks, picked round-robin

/// How queries share `Sync`s (see the module docs).
#[derive(Clone, Copy)]
pub struct Batching {
    /// `DB_READ_SYNC=batch`: the reads of a round trip share one `Sync`.
    pub reads: bool,
    /// `DB_WRITE_SYNC=group`: the writes of a round trip share one `Sync` (one commit).
    pub writes: bool,
    /// `DB_PIPELINE`: how many batches a connection may have in flight (sent, replies not yet read).
    pub depth: usize,
}

struct Job {
    /// How many times this job's group was rolled back and it was sent again.
    attempts: u8,
    query: Query,
    reply: oneshot::Sender<Result<Reply, DbError>>,
}

pub struct Pool {
    reads: Vec<mpsc::UnboundedSender<Job>>,
    /// Empty: writes share the read connections.
    writes: Vec<mpsc::UnboundedSender<Job>>,
    next_read: AtomicUsize,
    next_write: AtomicUsize,
}

impl Pool {
    pub async fn connect(url: &str, read_conns: usize, write_conns: usize, batching: Batching) -> Result<Pool, String> {
        let cfg = ConnConfig::parse(url)?;
        let lanes = |n: usize| {
            let cfg = cfg.clone();
            async move {
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    let conn = Conn::connect(&cfg).await?;
                    let (tx, rx) = mpsc::unbounded_channel();
                    tokio::spawn(conn_task(conn, rx, cfg.clone(), batching));
                    v.push(tx);
                }
                Ok::<_, String>(v)
            }
        };
        let reads = lanes(read_conns.max(1)).await?;
        let writes = lanes(write_conns).await?;
        Ok(Pool { reads, writes, next_read: AtomicUsize::new(0), next_write: AtomicUsize::new(0) })
    }

    /// (read connections, write connections)
    pub fn size(&self) -> (usize, usize) {
        (self.reads.len(), self.writes.len())
    }

    pub async fn query(&self, query: Query) -> Result<Reply, DbError> {
        let lane = if query.is_read() || self.writes.is_empty() {
            &self.reads[self.next_read.fetch_add(1, Ordering::Relaxed) % self.reads.len()]
        } else {
            &self.writes[self.next_write.fetch_add(1, Ordering::Relaxed) % self.writes.len()]
        };
        let (tx, rx) = oneshot::channel();
        lane.send(Job { attempts: 0, query, reply: tx }).map_err(|_| DbError::conn("database connection task stopped"))?;
        rx.await.map_err(|_| DbError::conn("database connection lost"))?
    }
}

/// Owns one connection, pipelined: a sender takes what's queued, sends it as one batch and moves on
/// to the next batch **without waiting for the replies**; a receiver reads the replies batch by batch,
/// in the order they were sent, and answers the callers. At most `batching.depth` batches are in flight
/// (`DB_PIPELINE`; default 1 = send, wait for every reply, then send the next). Depth 1 stays the default
/// because waiting is also what builds big batches: when Postgres is the bottleneck, ~11 queries per
/// round trip cost it less than ~1.3 (measured, see JOURNAL step 9). Deeper pipelines help latency when
/// Postgres has spare capacity and the network is slow.
///
/// Why: with Postgres on another machine, a round trip spends most of its time on the wire. Without
/// pipelining a connection sits idle for all of it; with it, the next batch is already on its way.
/// Each batch keeps its own `Sync`s, so a failed query or a rolled-back write group in one batch
/// doesn't touch the next one. Reads to retry and writes of a rolled-back group come back to the sender
/// and go first in a later batch.
///
/// On a connection error, everything in flight fails (its jobs are dropped), then the task reconnects,
/// failing new queries fast until it's back. Jobs waiting for a retry keep waiting for the new connection.
async fn conn_task(mut conn: Conn, mut rx: mpsc::UnboundedReceiver<Job>, cfg: ConnConfig, batching: Batching) {
    let (retry_tx, mut retry_rx) = mpsc::unbounded_channel::<Job>();
    loop {
        let Err(e) = pipeline(&mut conn, &mut rx, &mut retry_rx, &retry_tx, batching).await else { return };
        eprintln!("[db] connection error: {e}; reconnecting");
        conn = loop {
            match Conn::connect(&cfg).await {
                Ok(c) => break c,
                Err(err) => {
                    eprintln!("[db] reconnect failed: {err}");
                    while let Ok(job) = rx.try_recv() {
                        let _ = job.reply.send(Err(DbError::conn("database unreachable")));
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
    }
}

/// Runs one connection's sender and receiver side by side until either hits an I/O error (returned) or
/// the pool is gone (`Ok`). Whichever stops first drops the other, and with it every job in flight.
async fn pipeline(
    conn: &mut Conn,
    rx: &mut mpsc::UnboundedReceiver<Job>,
    retry_rx: &mut mpsc::UnboundedReceiver<Job>,
    retry_tx: &mpsc::UnboundedSender<Job>,
    batching: Batching,
) -> io::Result<()> {
    let Conn { r, w } = conn;
    let in_flight = std::sync::Arc::new(Semaphore::new(batching.depth.max(1)));
    let (flights_tx, mut flights_rx) = mpsc::unbounded_channel();

    let sender = async {
        let mut batch: Vec<Job> = Vec::with_capacity(MAX_BATCH);
        loop {
            // Wait for work (retries first), then for a free slot; everything that queued up meanwhile
            // joins the batch. With depth 1 that's exactly "what arrived during the last round trip".
            let first = tokio::select! {
                biased;
                Some(job) = retry_rx.recv() => job,
                job = rx.recv() => match job {
                    Some(job) => job,
                    None => return Ok(()),
                },
            };
            let slot = in_flight.clone().acquire_owned().await.expect("semaphore is never closed");
            #[cfg(test)]
            PEAK_IN_FLIGHT.fetch_max(batching.depth.max(1) - in_flight.available_permits(), Ordering::Relaxed);
            batch.push(first);
            while batch.len() < MAX_BATCH {
                match retry_rx.try_recv().or_else(|_| rx.try_recv()) {
                    Ok(job) => batch.push(job),
                    Err(_) => break,
                }
            }
            let flight = w.send_batch(&mut batch, batching).await?;
            let _ = flights_tx.send((flight, slot));
        }
    };
    let receiver = async {
        let mut retry = Vec::new();
        while let Some((flight, slot)) = flights_rx.recv().await {
            r.receive(flight, &mut retry).await?;
            for job in retry.drain(..) {
                let _ = retry_tx.send(job);
            }
            drop(slot); // retries are queued before the slot frees, so they go first
        }
        Ok(())
    };
    tokio::select! {
        result = sender => result,
        result = receiver => result,
    }
}

// ---------------------------------------------------------------------------------------------
// One connection

#[derive(Clone)]
struct ConnConfig {
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    database: String,
}

impl ConnConfig {
    /// `postgres://user:password@host:port/database?options` (options are ignored).
    fn parse(url: &str) -> Result<ConnConfig, String> {
        let rest = url
            .strip_prefix("postgres://")
            .or_else(|| url.strip_prefix("postgresql://"))
            .ok_or("DATABASE_URL must start with postgres://")?;
        let rest = rest.split_once('?').map_or(rest, |(r, _)| r);
        let (userinfo, hostdb) = rest.rsplit_once('@').unwrap_or(("", rest));
        let (user, password) = match userinfo.split_once(':') {
            Some((u, p)) => (percent_decode(u), Some(percent_decode(p))),
            None => (percent_decode(userinfo), None),
        };
        let (hostport, database) = hostdb.split_once('/').unwrap_or((hostdb, ""));
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            // [ipv6]:port
            let (h, p) = h.split_once(']').ok_or("bad IPv6 host in DATABASE_URL")?;
            (h.to_string(), p.strip_prefix(':').unwrap_or("5432").to_string())
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.to_string()),
                None => (hostport.to_string(), "5432".to_string()),
            }
        };
        let user = if user.is_empty() { std::env::var("USER").unwrap_or_default() } else { user };
        let database = if database.is_empty() { user.clone() } else { percent_decode(database) };
        Ok(ConnConfig {
            host: if host.is_empty() { "localhost".into() } else { host },
            port: port.parse().map_err(|_| "bad port in DATABASE_URL")?,
            user,
            password,
            database,
        })
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One connection, split in two halves so that sending and reading replies can run at the same time
/// (pipelining, see [`conn_task`]).
struct Conn {
    r: Reader,
    w: Writer,
}

/// The receiving half: replies are parsed out of `rbuf`.
struct Reader {
    rd: OwnedReadHalf,
    rbuf: Vec<u8>,
    rpos: usize,
}

/// The sending half: a batch is encoded into `wbuf` and written in one go.
struct Writer {
    wr: OwnedWriteHalf,
    wbuf: Vec<u8>,
}

/// A batch that has been sent and whose replies haven't been read yet, in the order they'll arrive.
struct Flight {
    reads: Vec<Job>,
    writes: Vec<Job>,
    singles: Vec<Job>,
}

impl Conn {
    async fn connect(cfg: &ConnConfig) -> Result<Conn, String> {
        let stream = TcpStream::connect((cfg.host.as_str(), cfg.port))
            .await
            .map_err(|e| format!("connect to {}:{}: {e}", cfg.host, cfg.port))?;
        let _ = stream.set_nodelay(true);
        let (rd, wr) = stream.into_split();
        let mut c = Conn {
            r: Reader { rd, rbuf: Vec::with_capacity(64 * 1024), rpos: 0 },
            w: Writer { wr, wbuf: Vec::with_capacity(8 * 1024) },
        };
        c.startup(cfg).await.map_err(|e| format!("Postgres startup: {e}"))?;
        c.prepare().await.map_err(|e| format!("Postgres prepare: {e}"))?;
        Ok(c)
    }

    async fn startup(&mut self, cfg: &ConnConfig) -> Result<(), String> {
        // StartupMessage: length, protocol 3.0, then key/value pairs.
        let mut m = Vec::new();
        m.extend_from_slice(&[0, 0, 0, 0]);
        m.extend_from_slice(&196608i32.to_be_bytes());
        for (k, v) in [("user", cfg.user.as_str()), ("database", cfg.database.as_str()), ("client_encoding", "UTF8")] {
            m.extend_from_slice(k.as_bytes());
            m.push(0);
            m.extend_from_slice(v.as_bytes());
            m.push(0);
        }
        m.push(0);
        let len = m.len() as i32;
        m[..4].copy_from_slice(&len.to_be_bytes());
        self.send(&m).await?;

        let mut scram: Option<Scram> = None;
        loop {
            let (tag, range) = self.read_msg().await.map_err(|e| e.to_string())?;
            let body = self.r.rbuf[range].to_vec(); // startup only: copying is fine
            match tag {
                b'R' => {
                    let code = i32::from_be_bytes(body[..4].try_into().unwrap());
                    let data = &body[4..];
                    match code {
                        0 => {} // AuthenticationOk
                        3 => {
                            // cleartext password
                            let pw = cfg.password.as_deref().ok_or("server asks for a password, DATABASE_URL has none")?;
                            let mut p = pw.as_bytes().to_vec();
                            p.push(0);
                            let msg = frame(b'p', &p);
                            self.send(&msg).await?;
                        }
                        10 => {
                            // SASL: pick SCRAM-SHA-256
                            let mechs: Vec<&[u8]> = data.split(|&b| b == 0).collect();
                            if !mechs.contains(&&b"SCRAM-SHA-256"[..]) {
                                return Err("server offers no SCRAM-SHA-256".into());
                            }
                            let pw = cfg.password.as_deref().ok_or("server asks for a password, DATABASE_URL has none")?;
                            let s = Scram::new(pw)?;
                            let first = s.client_first();
                            let mut p = b"SCRAM-SHA-256\0".to_vec();
                            p.extend_from_slice(&(first.len() as i32).to_be_bytes());
                            p.extend_from_slice(first.as_bytes());
                            let msg = frame(b'p', &p);
                            self.send(&msg).await?;
                            scram = Some(s);
                        }
                        11 => {
                            let s = scram.as_mut().ok_or("SASLContinue before SASL")?;
                            let fin = s.client_final(std::str::from_utf8(data).map_err(|_| "bad SCRAM message")?)?;
                            let msg = frame(b'p', fin.as_bytes());
                            self.send(&msg).await?;
                        }
                        12 => {
                            let s = scram.as_ref().ok_or("SASLFinal before SASL")?;
                            s.verify_server(std::str::from_utf8(data).map_err(|_| "bad SCRAM message")?)?;
                        }
                        other => return Err(format!("unsupported authentication method {other} (use scram-sha-256, password or trust)")),
                    }
                }
                b'E' => return Err(parse_error(&body).to_string()),
                b'Z' => return Ok(()),
                _ => {} // ParameterStatus, BackendKeyData, NoticeResponse
            }
        }
    }

    async fn prepare(&mut self) -> Result<(), String> {
        let mut m = Vec::new();
        for (name, sql, types) in STATEMENTS {
            let mut p = Vec::new();
            p.extend_from_slice(name.as_bytes());
            p.push(0);
            p.extend_from_slice(sql.as_bytes());
            p.push(0);
            p.extend_from_slice(&(types.len() as i16).to_be_bytes());
            for t in types {
                p.extend_from_slice(&t.to_be_bytes());
            }
            m.extend_from_slice(&frame(b'P', &p));
        }
        m.extend_from_slice(&frame(b'S', &[]));
        self.send(&m).await?;
        let mut error = None;
        loop {
            let (tag, range) = self.read_msg().await.map_err(|e| e.to_string())?;
            match tag {
                b'E' => error = Some(parse_error(&self.r.rbuf[range]).to_string()),
                b'Z' => return error.map_or(Ok(()), Err),
                _ => {} // ParseComplete, notices
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.w.wr.write_all(bytes).await.map_err(|e| e.to_string())
    }

    async fn read_msg(&mut self) -> io::Result<(u8, std::ops::Range<usize>)> {
        self.r.read_msg().await
    }

    /// One batch, sent and then fully answered before returning (no pipelining; tests use this).
    #[cfg(test)]
    async fn round_trip(&mut self, batch: &mut Vec<Job>, batching: Batching, retry: &mut Vec<Job>) -> io::Result<()> {
        let flight = self.w.send_batch(batch, batching).await?;
        self.r.receive(flight, retry).await
    }
}

impl Writer {
    /// One write for the whole batch: the reads (under one `Sync` if batched), then the writes (under one
    /// `Sync` = one commit if grouped, else one `Sync` each). Replies will come back in that order, which
    /// the returned [`Flight`] records. On an I/O error the jobs are dropped, which fails them for their
    /// callers.
    async fn send_batch(&mut self, batch: &mut Vec<Job>, batching: Batching) -> io::Result<Flight> {
        let (mut reads, mut writes): (Vec<Job>, Vec<Job>) = batch.drain(..).partition(|j| j.query.is_read());
        // Ungrouped kinds take the one-Sync-per-query path, in order, after the groups.
        let mut singles: Vec<Job> = Vec::new();
        if !batching.reads {
            singles.append(&mut reads);
        }
        if !batching.writes {
            singles.append(&mut writes);
        }

        self.wbuf.clear();
        for group in [&reads, &writes] {
            for job in group.iter() {
                encode_exec(&mut self.wbuf, &job.query);
            }
            if !group.is_empty() {
                sync(&mut self.wbuf);
            }
        }
        for job in &singles {
            encode_exec(&mut self.wbuf, &job.query);
            sync(&mut self.wbuf);
        }
        self.wr.write_all(&self.wbuf).await?;
        if self.wbuf.capacity() > 256 * 1024 {
            self.wbuf = Vec::with_capacity(8 * 1024);
        }
        let n_writes = writes.len() + singles.iter().filter(|j| !j.query.is_read()).count();
        ROUND_TRIPS.fetch_add(1, Ordering::Relaxed);
        QUERIES.fetch_add((reads.len() + writes.len() + singles.len()) as u64, Ordering::Relaxed);
        SYNCS.fetch_add((usize::from(!reads.is_empty()) + usize::from(!writes.is_empty()) + singles.len()) as u64, Ordering::Relaxed);
        WRITES.fetch_add(n_writes as u64, Ordering::Relaxed);
        COMMITS.fetch_add((usize::from(!writes.is_empty()) + (n_writes - writes.len())) as u64, Ordering::Relaxed);
        Ok(Flight { reads, writes, singles })
    }
}

impl Reader {
    /// The replies of one sent batch, in the order it was sent. Reads skipped after a query error and
    /// writes of a rolled-back group go to `retry`. On an I/O error the unanswered jobs are dropped,
    /// which fails them for their callers.
    async fn receive(&mut self, flight: Flight, retry: &mut Vec<Job>) -> io::Result<()> {
        let Flight { reads, writes, singles } = flight;
        if !reads.is_empty() {
            self.read_group(reads, retry).await?;
        }
        if !writes.is_empty() {
            self.write_group(writes, retry).await?;
        }
        for job in singles {
            let result = self.read_reply().await?;
            let _ = job.reply.send(result);
        }
        Ok(())
    }

    /// Replies of a read group: each ends at its CommandComplete, the group at one ReadyForQuery.
    /// After an error Postgres skips the rest of the group; those reads go to `retry`.
    async fn read_group(&mut self, reads: Vec<Job>, retry: &mut Vec<Job>) -> io::Result<()> {
        let mut pending = reads.into_iter();
        let mut reply = Reply::default();
        loop {
            let (tag, range) = self.read_msg().await?;
            let body = &self.rbuf[range];
            match tag {
                b'D' => {
                    reply.rows.extend_from_slice(body);
                    reply.nrows += 1;
                }
                b'C' => {
                    reply.affected = command_count(body);
                    if let Some(job) = pending.next() {
                        let _ = job.reply.send(Ok(std::mem::take(&mut reply)));
                    }
                }
                b'E' => {
                    let err = parse_error(body);
                    reply = Reply::default();
                    if let Some(job) = pending.next() {
                        let _ = job.reply.send(Err(err));
                    }
                }
                b'Z' => break,
                _ => {} // BindComplete, NoticeResponse, ParameterStatus
            }
        }
        retry.extend(pending);
        Ok(())
    }

    /// Replies of a write group (one implicit transaction). Nothing is answered before the group's
    /// ReadyForQuery: only then is the commit known. Status 'I' (idle) means committed.
    async fn write_group(&mut self, writes: Vec<Job>, retry: &mut Vec<Job>) -> io::Result<()> {
        let mut results: Vec<Reply> = Vec::with_capacity(writes.len());
        let mut reply = Reply::default();
        let mut failed: Option<(usize, DbError)> = None;
        let status = loop {
            let (tag, range) = self.read_msg().await?;
            let body = &self.rbuf[range];
            match tag {
                b'D' => {
                    reply.rows.extend_from_slice(body);
                    reply.nrows += 1;
                }
                b'C' => {
                    reply.affected = command_count(body);
                    results.push(std::mem::take(&mut reply));
                }
                b'E' => {
                    // The write being executed failed; Postgres rolls the group back and skips the rest.
                    if failed.is_none() {
                        failed = Some((results.len(), parse_error(body)));
                    }
                }
                b'Z' => break body.first().copied().unwrap_or(b'?'),
                _ => {}
            }
        };
        if failed.is_none() && status == b'I' && results.len() == writes.len() {
            // Committed: every write gets its reply now.
            for (job, result) in writes.into_iter().zip(results) {
                let _ = job.reply.send(Ok(result));
            }
            return Ok(());
        }
        // Rolled back: nothing in this group was committed. The write that failed gets its error
        // (unless it's a retryable conflict); every other write is sent again.
        let (culprit, err) = match failed {
            Some((i, e)) => (Some(i), Some(e)),
            None => (None, None),
        };
        let retry_all = err.as_ref().is_none_or(|e| e.code.starts_with("40"));
        let mut err = err;
        for (i, mut job) in writes.into_iter().enumerate() {
            if Some(i) == culprit && !retry_all {
                let _ = job.reply.send(Err(err.take().unwrap()));
            } else if !retry_all {
                // Rolled back only because another write in its group failed: not this write's fault, so
                // it doesn't use up an attempt. Every such round removes at least one failing write, so it
                // always ends, however many failing writes a group had.
                retry.push(job);
            } else if job.attempts + 1 >= MAX_ATTEMPTS {
                let e = DbError::conn(format!("write rolled back {} times, giving up", job.attempts + 1));
                let _ = job.reply.send(Err(e));
            } else {
                job.attempts += 1;
                retry.push(job);
            }
        }
        Ok(())
    }

    /// Messages up to the next ReadyForQuery: rows, the command tag, or an error.
    async fn read_reply(&mut self) -> io::Result<Result<Reply, DbError>> {
        let mut reply = Reply::default();
        let mut error = None;
        loop {
            let (tag, range) = self.read_msg().await?;
            let body = &self.rbuf[range];
            match tag {
                b'D' => {
                    reply.rows.extend_from_slice(body);
                    reply.nrows += 1;
                }
                b'C' => reply.affected = command_count(body),
                b'E' => error = Some(parse_error(body)),
                b'Z' => return Ok(error.map_or(Ok(reply), Err)),
                _ => {} // BindComplete, NoData, NoticeResponse, ParameterStatus
            }
        }
    }

    /// Next backend message: its type and where its body is in `rbuf` (valid until the next call).
    async fn read_msg(&mut self) -> io::Result<(u8, std::ops::Range<usize>)> {
        loop {
            let avail = &self.rbuf[self.rpos..];
            if avail.len() >= 5 {
                let len = i32::from_be_bytes(avail[1..5].try_into().unwrap()) as usize;
                if len < 4 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "bad message length from Postgres"));
                }
                if avail.len() > len {
                    let tag = avail[0];
                    let range = self.rpos + 5..self.rpos + 1 + len;
                    self.rpos += 1 + len;
                    return Ok((tag, range));
                }
            }
            // Need more bytes: drop what's consumed, then read.
            if self.rpos > 0 {
                self.rbuf.drain(..self.rpos);
                self.rpos = 0;
            }
            if self.rbuf.capacity() - self.rbuf.len() < 16 * 1024 {
                self.rbuf.reserve(64 * 1024);
            }
            // read_buf fills the Vec's spare capacity directly (no zeroing first).
            if self.rd.read_buf(&mut self.rbuf).await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Postgres closed the connection"));
            }
        }
    }
}

/// `CommandComplete` tag ("SELECT 20", "INSERT 0 1"): the count is the last word.
fn command_count(body: &[u8]) -> u64 {
    let text = body.strip_suffix(&[0]).unwrap_or(body);
    text.rsplit(|&b| b == b' ').next().and_then(|w| std::str::from_utf8(w).ok()?.parse().ok()).unwrap_or(0)
}

/// `Bind` + `Execute` + `Sync` for one query on its own.
#[cfg(test)]
fn encode(w: &mut Vec<u8>, q: &Query) {
    encode_exec(w, q);
    sync(w);
}

/// `Sync`: ends the implicit transaction (commit), flush, then `ReadyForQuery`.
fn sync(w: &mut Vec<u8>) {
    w.extend_from_slice(&[b'S', 0, 0, 0, 4]);
}

/// `Bind` (all parameters and results binary) + `Execute` for one query (no `Sync`).
fn encode_exec(w: &mut Vec<u8>, q: &Query) {
    match q {
        Query::Feed => bind(w, "feed", &[&FEED_SIZE.to_be_bytes()]),
        Query::Post(id) => bind(w, "post", &[&id.to_be_bytes()]),
        Query::Create { user, body } => bind(w, "create", &[&user.to_be_bytes(), body.as_bytes()]),
        Query::Like { user, post } => bind(w, "like", &[&user.to_be_bytes(), &post.to_be_bytes()]),
        Query::Health => bind(w, "health", &[]),
        #[cfg(test)]
        Query::Named(name) => bind(w, name, &[]),
    }
    // Execute the unnamed portal, no row limit.
    w.extend_from_slice(&[b'E', 0, 0, 0, 9, 0, 0, 0, 0, 0]);
}

fn bind(w: &mut Vec<u8>, stmt: &str, params: &[&[u8]]) {
    w.push(b'B');
    let len_at = w.len();
    w.extend_from_slice(&[0; 4]);
    w.push(0); // unnamed portal
    w.extend_from_slice(stmt.as_bytes());
    w.push(0);
    w.extend_from_slice(&[0, 1, 0, 1]); // one parameter format code: binary (for all)
    w.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for p in params {
        w.extend_from_slice(&(p.len() as i32).to_be_bytes());
        w.extend_from_slice(p);
    }
    w.extend_from_slice(&[0, 1, 0, 1]); // one result format code: binary (for all)
    let len = (w.len() - len_at) as i32;
    w[len_at..len_at + 4].copy_from_slice(&len.to_be_bytes());
}

/// A frontend message: type, length, body.
fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(5 + body.len());
    m.push(tag);
    m.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    m.extend_from_slice(body);
    m
}

/// ErrorResponse fields: 'C' = SQLSTATE, 'M' = message.
fn parse_error(body: &[u8]) -> DbError {
    let mut e = DbError { code: String::new(), message: String::from("unknown Postgres error") };
    for field in body.split(|&b| b == 0) {
        if let Some((&kind, value)) = field.split_first() {
            let value = String::from_utf8_lossy(value).into_owned();
            match kind {
                b'C' => e.code = value,
                b'M' => e.message = value,
                _ => {}
            }
        }
    }
    e
}

// ---------------------------------------------------------------------------------------------
// SCRAM-SHA-256 (RFC 5802 / 7677), the way Postgres uses it: no channel binding, empty username.

struct Scram {
    password: String,
    client_nonce: String,
    /// client-first-message-bare + "," + server-first + "," + client-final-without-proof
    auth_message: String,
    salted_password: [u8; 32],
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

impl Scram {
    fn new(password: &str) -> Result<Scram, String> {
        let mut raw = [0u8; 18];
        getrandom::getrandom(&mut raw).map_err(|e| format!("random nonce: {e}"))?;
        Ok(Scram { password: password.to_string(), client_nonce: B64.encode(raw), auth_message: String::new(), salted_password: [0; 32] })
    }

    fn client_first_bare(&self) -> String {
        format!("n=,r={}", self.client_nonce)
    }

    fn client_first(&self) -> String {
        format!("n,,{}", self.client_first_bare())
    }

    /// From server-first (`r=...,s=...,i=...`), compute the client-final message with the proof.
    fn client_final(&mut self, server_first: &str) -> Result<String, String> {
        let (mut nonce, mut salt, mut iters) = (None, None, None);
        for part in server_first.split(',') {
            match part.split_at_checked(2) {
                Some(("r=", v)) => nonce = Some(v),
                Some(("s=", v)) => salt = Some(B64.decode(v).map_err(|_| "bad SCRAM salt")?),
                Some(("i=", v)) => iters = Some(v.parse::<u32>().map_err(|_| "bad SCRAM iteration count")?),
                _ => {}
            }
        }
        let nonce = nonce.ok_or("SCRAM: no nonce")?;
        if !nonce.starts_with(&self.client_nonce) {
            return Err("SCRAM: server nonce doesn't extend ours".into());
        }
        let salt = salt.ok_or("SCRAM: no salt")?;
        let iters = iters.ok_or("SCRAM: no iteration count")?;

        // SaltedPassword = Hi(password, salt, i), i.e. PBKDF2-HMAC-SHA256 with one 32-byte block.
        let pw = self.password.as_bytes();
        let mut u = hmac(pw, &[&salt, &1u32.to_be_bytes()]);
        let mut salted = u;
        for _ in 1..iters {
            u = hmac(pw, &[&u]);
            for (s, x) in salted.iter_mut().zip(u) {
                *s ^= x;
            }
        }
        self.salted_password = salted;

        let client_key = hmac(&salted, &[b"Client Key"]);
        let stored_key: [u8; 32] = Sha256::digest(client_key).into();
        let without_proof = format!("c=biws,r={nonce}"); // biws = base64("n,,")
        self.auth_message = format!("{},{},{}", self.client_first_bare(), server_first, without_proof);
        let signature = hmac(&stored_key, &[self.auth_message.as_bytes()]);
        let proof: Vec<u8> = client_key.iter().zip(signature).map(|(k, s)| k ^ s).collect();
        Ok(format!("{without_proof},p={}", B64.encode(proof)))
    }

    /// Check the server's signature (`v=...`): proves the server knows the password too.
    fn verify_server(&self, server_final: &str) -> Result<(), String> {
        let v = server_final.strip_prefix("v=").ok_or("SCRAM: unexpected server-final")?;
        let server_key = hmac(&self.salted_password, &[b"Server Key"]);
        let expected = hmac(&server_key, &[self.auth_message.as_bytes()]);
        if B64.decode(v).map_err(|_| "SCRAM: bad server signature")? == expected {
            Ok(())
        } else {
            Err("SCRAM: server signature mismatch".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        let c = ConnConfig::parse("postgres://feed:p%40ss:w0rd@10.0.0.5:5433/feed?sslmode=disable").unwrap();
        assert_eq!((c.user.as_str(), c.password.as_deref(), c.host.as_str(), c.port, c.database.as_str()),
                   ("feed", Some("p@ss:w0rd"), "10.0.0.5", 5433, "feed"));
        let c = ConnConfig::parse("postgresql://me@localhost/db").unwrap();
        assert_eq!((c.user.as_str(), c.password, c.port, c.database.as_str()), ("me", None, 5432, "db"));
        let c = ConnConfig::parse("postgres://u:p@[::1]:6000/d").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("::1", 6000));
    }

    /// RFC 7677 section 3 test vector (user "user", password "pencil").
    #[test]
    fn scram_rfc7677_vector() {
        let mut s = Scram::new("pencil").unwrap();
        s.client_nonce = "rOprNGfwEbeRWgbNEkqO".into();
        // The RFC's messages carry n=user; Postgres sends n= (empty). Build the RFC's bare message.
        let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let fin = {
            // same computation as client_final, with the RFC's client-first-bare
            let salt = B64.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
            let pw = b"pencil";
            let mut u = hmac(pw, &[&salt, &1u32.to_be_bytes()]);
            let mut salted = u;
            for _ in 1..4096 {
                u = hmac(pw, &[&u]);
                for (a, b) in salted.iter_mut().zip(u) {
                    *a ^= b;
                }
            }
            let client_key = hmac(&salted, &[b"Client Key"]);
            let stored_key: [u8; 32] = Sha256::digest(client_key).into();
            let without = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
            let auth = format!("n=user,r=rOprNGfwEbeRWgbNEkqO,{server_first},{without}");
            let sig = hmac(&stored_key, &[auth.as_bytes()]);
            let proof: Vec<u8> = client_key.iter().zip(sig).map(|(k, s)| k ^ s).collect();
            format!("{without},p={}", B64.encode(proof))
        };
        assert_eq!(fin, "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=");
        // And the real code path produces a well-formed final message for that server-first.
        let real = s.client_final(server_first).unwrap();
        assert!(real.starts_with("c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p="));
    }

    #[test]
    fn encodes_bind_execute_sync() {
        let mut w = Vec::new();
        encode(&mut w, &Query::Post(42));
        // B, len, portal "", "post\0", formats [1], 1 param of 8 bytes, result formats [1]; then E and S.
        let mut expect = vec![b'B'];
        let body: Vec<u8> = [&[0u8][..], b"post\0", &[0, 1, 0, 1], &[0, 1], &[0, 0, 0, 8], &42i64.to_be_bytes(), &[0, 1, 0, 1]].concat();
        expect.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        expect.extend_from_slice(&body);
        expect.extend_from_slice(&[b'E', 0, 0, 0, 9, 0, 0, 0, 0, 0, b'S', 0, 0, 0, 4]);
        assert_eq!(w, expect);
    }

    /// Against a real Postgres (`TEST_DATABASE_URL`, e.g. a copy of feed_seed; skipped when unset):
    /// a read that fails inside a one-Sync group gets its error, the reads Postgres skipped after it
    /// come back in `retry`, and they succeed on the next round trip.
    #[tokio::test]
    async fn read_group_error_and_retry() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL not set: skipping");
            return;
        };
        let cfg = ConnConfig::parse(&url).unwrap();
        let mut conn = Conn::connect(&cfg).await.unwrap();
        // An extra statement that always fails (division by zero, SQLSTATE 22012).
        let mut p = b"divzero\0SELECT 1/0\0".to_vec();
        p.extend_from_slice(&0i16.to_be_bytes());
        let mut m = frame(b'P', &p);
        m.extend_from_slice(&frame(b'S', &[]));
        conn.send(&m).await.unwrap();
        while conn.read_msg().await.unwrap().0 != b'Z' {}

        let mut receivers = Vec::new();
        let mut batch = Vec::new();
        for q in [Query::Post(1), Query::Named("divzero"), Query::Post(2), Query::Post(3)] {
            let (tx, rx) = oneshot::channel();
            batch.push(Job { attempts: 0, query: q, reply: tx });
            receivers.push(rx);
        }
        let mut retry = Vec::new();
        let both = Batching { reads: true, writes: true, depth: 1 };
        conn.round_trip(&mut batch, both, &mut retry).await.unwrap();
        let mut rx = receivers.into_iter();
        let first = rx.next().unwrap().await.unwrap().expect("post 1 before the error succeeds");
        assert_eq!(first.nrows, 1);
        let err = rx.next().unwrap().await.unwrap().err().expect("divzero fails");
        assert_eq!(err.code, "22012");
        assert_eq!(retry.len(), 2, "posts 2 and 3 were skipped and come back for a retry");

        let mut again = std::mem::take(&mut retry);
        conn.round_trip(&mut again, both, &mut retry).await.unwrap();
        for r in rx {
            assert_eq!(r.await.unwrap().expect("retried read succeeds").nrows, 1);
        }
        assert!(retry.is_empty());
    }

    /// Group commit against a real Postgres (`TEST_DATABASE_URL`; skipped when unset): one failing write
    /// rolls the group back, only it gets an error, nothing is committed, and the others succeed on retry.
    #[tokio::test]
    async fn write_group_rollback_and_retry() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL not set: skipping");
            return;
        };
        let cfg = ConnConfig::parse(&url).unwrap();
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut check = Conn::connect(&cfg).await.unwrap();
        let marker = format!("group-commit-test-{}", std::process::id());

        let mut receivers = Vec::new();
        let mut batch = Vec::new();
        for q in [
            Query::Like { user: 7, post: 11 },
            Query::Like { user: 7, post: 999_999_999 }, // no such post: 23503, rolls the group back
            Query::Create { user: 7, body: marker.clone() },
            Query::Like { user: 8, post: 12 },
        ] {
            let (tx, rx) = oneshot::channel();
            batch.push(Job { attempts: 0, query: q, reply: tx });
            receivers.push(rx);
        }
        let both = Batching { reads: true, writes: true, depth: 1 };
        let mut retry = Vec::new();
        conn.round_trip(&mut batch, both, &mut retry).await.unwrap();
        let mut rx: Vec<_> = receivers.into_iter().collect();
        let failed = rx.remove(1).await.unwrap().err().expect("like on a missing post fails");
        assert_eq!(failed.code, "23503");
        assert_eq!(retry.len(), 3, "the three other writes come back for a retry");
        assert!(retry.iter().all(|j| j.attempts == 0), "innocent writes don't use up attempts");

        // Nothing of the rolled-back group is visible.
        async fn count(c: &mut Conn, marker: String) -> String {
            let mut body = format!("SELECT count(*) FROM posts WHERE body = '{marker}'").into_bytes();
            body.push(0);
            c.send(&frame(b'Q', &body)).await.unwrap();
            let mut n = String::new();
            loop {
                let (tag, range) = c.read_msg().await.unwrap();
                if tag == b'D' {
                    n = String::from_utf8_lossy(&c.r.rbuf[range][6..]).into_owned(); // 1 column, text
                }
                if tag == b'Z' {
                    return n;
                }
            }
        }
        assert_eq!(count(&mut check, marker.clone()).await, "0", "rolled back: the new post must not exist");

        let mut again = std::mem::take(&mut retry);
        conn.round_trip(&mut again, both, &mut retry).await.unwrap();
        assert!(retry.is_empty());
        for r in rx {
            r.await.unwrap().expect("retried write is committed");
        }
        assert_eq!(count(&mut check, marker).await, "1", "committed after the retry");
    }

    /// Pipelining against a real Postgres (`TEST_DATABASE_URL`; skipped when unset): one connection, many
    /// concurrent callers, so batches go out while earlier replies are still coming back. Every caller
    /// must get its own correct answer: reads their row, likes on a missing post their 23503 (each one
    /// rolling back its own write group only), new posts committed, and more than one batch in flight.
    #[tokio::test]
    async fn pipelined_batches_answer_the_right_callers() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL not set: skipping");
            return;
        };
        let pool = std::sync::Arc::new(
            Pool::connect(&url, 1, 0, Batching { reads: true, writes: true, depth: 8 }).await.unwrap(),
        );
        let marker = format!("pipeline-test-{}", std::process::id());
        let mut tasks = Vec::new();
        for i in 0..600i64 {
            let pool = pool.clone();
            let marker = marker.clone();
            tasks.push(tokio::spawn(async move {
                match i % 6 {
                    0 | 1 | 2 => {
                        let id = 1 + i % 50;
                        let r = pool.query(Query::Post(id)).await.expect("read succeeds");
                        let mut rows = Rows::new(&r);
                        assert_eq!(rows.next_row().map(|_| rows.int()), Some(id), "read {i} got another caller's row");
                    }
                    3 => {
                        let e = pool.query(Query::Like { user: 7, post: 999_000_000 + i }).await.err().expect("missing post");
                        assert_eq!(e.code, "23503", "like {i}");
                    }
                    4 => {
                        pool.query(Query::Like { user: 1 + i % 100, post: 1 + i % 40 }).await.expect("like succeeds");
                    }
                    _ => {
                        let r = pool.query(Query::Create { user: 9, body: format!("{marker}-{i}") }).await.expect("create");
                        assert_eq!(r.nrows, 1);
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert!(PEAK_IN_FLIGHT.load(Ordering::Relaxed) > 1, "batches never overlapped: not pipelined");
        // All 100 posts were committed exactly once.
        let cfg = ConnConfig::parse(&url).unwrap();
        let mut c = Conn::connect(&cfg).await.unwrap();
        let mut body = format!("SELECT count(*) FROM posts WHERE body LIKE '{marker}-%'").into_bytes();
        body.push(0);
        c.send(&frame(b'Q', &body)).await.unwrap();
        let mut n = String::new();
        loop {
            let (tag, range) = c.read_msg().await.unwrap();
            if tag == b'D' {
                n = String::from_utf8_lossy(&c.r.rbuf[range][6..]).into_owned();
            }
            if tag == b'Z' {
                break;
            }
        }
        assert_eq!(n, "100");
    }

    #[test]
    fn walks_rows() {
        // Two rows of (int8, text, NULL).
        let mut r = Reply::default();
        for (id, s) in [(7i64, "hi"), (8, "yo")] {
            r.rows.extend_from_slice(&3i16.to_be_bytes());
            r.rows.extend_from_slice(&8i32.to_be_bytes());
            r.rows.extend_from_slice(&id.to_be_bytes());
            r.rows.extend_from_slice(&(s.len() as i32).to_be_bytes());
            r.rows.extend_from_slice(s.as_bytes());
            r.rows.extend_from_slice(&(-1i32).to_be_bytes());
        }
        let mut rows = Rows::new(&r);
        let mut seen = Vec::new();
        while let Some(3) = rows.next_row() {
            seen.push((rows.int(), rows.bytes().to_vec(), rows.col().is_none()));
        }
        assert_eq!(seen, vec![(7, b"hi".to_vec(), true), (8, b"yo".to_vec(), true)]);
    }
}
