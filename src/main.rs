//! Feed API (challenge SPEC.md): hand-written HTTP/1.1 (see http.rs) on a multi-thread tokio runtime,
//! sqlx Postgres pool (PgPool), HS256 JWT auth (jsonwebtoken), own gzip encoder (see gzip.rs).

mod auth;
mod error;
mod extract;
mod gzip;
mod health;
mod http;
mod json;
mod net;
mod pg;
mod posts;
mod routes;

use std::{env, net::SocketAddr, sync::Arc, time::{Duration, Instant}};

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::net::{TcpListener, TcpSocket};

/// mimalloc as the global allocator (Cargo feature `mimalloc`, on by default): per-thread pages of
/// same-sized blocks, cheap frees from other threads (tokio moves tasks between threads), and unused
/// memory returned to the OS. Build with `--no-default-features` for the system allocator (A/B runs).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Which Postgres client serves the queries (`DB_DRIVER`).
pub enum Db {
    /// Our own client (src/pg.rs), the default.
    Own(pg::Pool),
    /// sqlx's pool, kept for A/B runs.
    Sqlx(PgPool),
}

pub struct AppState {
    pub db: Db,
    pub jwt_key: DecodingKey,
    pub jwt_validation: Validation,
    pub started: Instant,
}

pub type SharedState = Arc<AppState>;

/// Listen backlog (the kernel caps it at net.core.somaxconn).
const LISTEN_BACKLOG: u32 = 65535;

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

fn main() {
    // Cores the process may run on: available_parallelism() uses sched_getaffinity (and cgroup
    // CPU quotas) on Linux, so systemd CPUAffinity/AllowedCPUs and `taskset` are respected.
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    // Same value tokio would pick by default; set explicitly so it is visible and logged.
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores)
        .enable_all()
        .build()
        .expect("could not build the tokio runtime")
        .block_on(run(cores));
}

async fn run(cores: usize) {
    let started = Instant::now();
    let database_url = env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let jwt_secret = env::var("JWT_SECRET").expect("JWT_SECRET must be set");
    let host = env_or("HOST", "127.0.0.1");
    let port: u16 = env_or("PORT", "3000").parse().expect("PORT must be an integer");
    let extra_port: Option<u16> = env::var("EXTRA_PORT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().expect("EXTRA_PORT must be an integer"));
    // DB_DRIVER=own (default): our own Postgres client, DB_CONNS connections (default 16: each carries
    // many queries per round trip, and each is one Postgres process, i.e. at most one core of the
    // database box; 16 ~ one per core of the benchmark's 16-core database box, whatever the app box's
    // core count). DB_DRIVER=sqlx: sqlx's pool of DB_POOL connections.
    let driver = env_or("DB_DRIVER", "own");
    let (db, db_desc) = match driver.as_str() {
        "own" => {
            let conns: usize = match env::var("DB_CONNS") {
                Ok(v) if !v.is_empty() => v.parse().expect("DB_CONNS must be an integer"),
                _ => 16,
            };
            // DB_READ_SYNC=batch (default): the reads of a round trip share one Sync; each: a Sync per read.
            // DB_WRITE_SYNC=group (default): the writes of a round trip share one Sync = one commit (group
            // commit); each: a commit per write. DB_WRITE_CONNS: connections only for writes (default 0 = writes
            // share the read connections; dedicated write lanes measured worse locally: higher p99).
            let flag = |key: &str, on: &str, off: &str| {
                let v = env_or(key, on);
                if v == on { true } else if v == off { false } else { panic!("{key} must be {on} or {off} (got {v:?})") }
            };
            // DB_PIPELINE: batches a connection may have in flight before reading their replies (default 1 =
            // send a batch, wait for all its replies, then send the next). Measured in Docker with 0-1 ms of
            // added delay: when Postgres is the bottleneck, waiting builds bigger batches (~11 vs ~1.3 queries
            // per round trip), which costs Postgres less per query, so depth 1 had the best throughput and
            // p99; depth 4 only helped p99 at light load (6.4 -> 5.3 ms at 1 ms delay). See JOURNAL step 9.
            let depth: usize = match env::var("DB_PIPELINE") {
                Ok(v) if !v.is_empty() => v.parse().expect("DB_PIPELINE must be an integer"),
                _ => 1,
            };
            let batching = pg::Batching {
                reads: flag("DB_READ_SYNC", "batch", "each"),
                writes: flag("DB_WRITE_SYNC", "group", "each"),
                depth: depth.clamp(1, 64),
            };
            let write_conns: usize = match env::var("DB_WRITE_CONNS") {
                Ok(v) if !v.is_empty() => v.parse().expect("DB_WRITE_CONNS must be an integer"),
                _ => 0,
            };
            let pool = pg::Pool::connect(&database_url, conns.clamp(1, 512), write_conns.min(512 - conns.min(511)), batching)
                .await
                .expect("could not connect to Postgres");
            if env::var("DB_STATS").is_ok_and(|v| v == "1") {
                pg::spawn_stats_logger();
            }
            let (r, w) = pool.size();
            let reads = if batching.reads { "reads under one Sync" } else { "a Sync per read" };
            let writes = if batching.writes { "group commit" } else { "a commit per write" };
            let desc = format!(
                "own Postgres client, {r} read + {w} write connections, {reads}, {writes}, pipeline depth {}",
                batching.depth
            );
            (Db::Own(pool), desc)
        }
        "sqlx" => {
            // Single process: pool = min(128, 8 x cores) (8/16/32/64/128 at 1/2/4/8/16 cores), override with DB_POOL.
            let pool_max: u32 = match env::var("DB_POOL") {
                Ok(v) if !v.is_empty() => v.parse().expect("DB_POOL must be an integer"),
                _ => (8 * cores).min(128) as u32,
            };
            // test_before_acquire (sqlx default: on) pings every idle connection (Sync -> ReadyForQuery)
            // before handing it out: a full extra round trip per request. Off here; a connection that died
            // fails its next query (one 500) and sqlx closes it. DB_TEST_BEFORE_ACQUIRE=1 turns it back on.
            let test_before_acquire = env::var("DB_TEST_BEFORE_ACQUIRE").is_ok_and(|v| v == "1");
            // sqlx defaults otherwise (min 0 connections, idle timeout 10 min, max lifetime 30 min,
            // statement cache 100 per connection); acquire timeout lowered from 30 s to 5 s.
            let pool = PgPoolOptions::new()
                .max_connections(pool_max)
                .test_before_acquire(test_before_acquire)
                .acquire_timeout(Duration::from_secs(5))
                .connect(&database_url)
                .await
                .expect("could not connect to Postgres");
            (Db::Sqlx(pool), format!("sqlx pool max {pool_max}, test_before_acquire {test_before_acquire}"))
        }
        other => panic!("DB_DRIVER must be own or sqlx (got {other:?})"),
    };

    // GZIP=own (default) | own-fixed | libdeflate | flate2 | off; GZIP_MIN = smallest body to compress.
    let gzip_min = env::var("GZIP_MIN").ok().filter(|s| !s.is_empty()).map(|s| s.parse().expect("GZIP_MIN must be an integer"));
    let (gzip_mode, gzip_min) = gzip::init(&env_or("GZIP", ""), gzip_min);
    // TCP_DEFER_ACCEPT=<seconds> (default 5, 0 = off); TCP_QUICKACK=accept (default) | read | on. Linux only.
    let (defer_accept_s, quickack) = net::init(&env_or("TCP_DEFER_ACCEPT", ""), &env_or("TCP_QUICKACK", ""));
    let allocator = if cfg!(feature = "mimalloc") { "mimalloc" } else { "system" };

    let state = Arc::new(AppState {
        db,
        jwt_key: DecodingKey::from_secret(jwt_secret.as_bytes()),
        jwt_validation: Validation::new(Algorithm::HS256),
        started,
    });

    // Listeners per port: one per core by default, override with LISTENERS (1 = the old single listener).
    let listeners_per_port: usize = match env::var("LISTENERS") {
        Ok(v) if !v.is_empty() => v.parse().expect("LISTENERS must be an integer"),
        _ => cores,
    }
    .max(1);

    // PORT, plus EXTRA_PORT if set: the same state and pool served on `listeners_per_port`
    // SO_REUSEPORT sockets per port. The kernel spreads new connections across them (Linux hashes
    // each connection to one socket); each socket has its own accept queue and accept loop task.
    let mut ports = vec![port];
    ports.extend(extra_port);
    let binds = ports.iter().flat_map(|&p| (0..listeners_per_port).map(move |i| (p, i)));
    for (p, i) in binds {
        let listener = bind(&host, p).await;
        if i == 0 {
            println!(
                "[server] listening on http://{} x{listeners_per_port} SO_REUSEPORT (pid {}, {cores} tokio workers, {db_desc}, gzip {gzip_mode:?} >= {gzip_min} B, allocator {allocator}, TCP_DEFER_ACCEPT {defer_accept_s}s, quickack {quickack:?}{linux})",
                listener.local_addr().expect("local_addr"),
                std::process::id(),
                linux = if cfg!(target_os = "linux") { "" } else { ", TCP options inactive: not Linux" }
            );
        }
        // One task per connection, HTTP/1.1 keep-alive with no idle timeout.
        tokio::spawn(http::accept_loop(listener, state.clone()));
    }
    shutdown_signal().await;
}

/// tokio's TcpListener::bind() hard-codes a backlog of 1024; build the socket ourselves to raise it.
/// SO_REUSEPORT lets several sockets (in this process) listen on the same port.
async fn bind(host: &str, port: u16) -> TcpListener {
    let addr: SocketAddr = tokio::net::lookup_host((host, port))
        .await
        .expect("could not resolve HOST")
        .next()
        .expect("HOST resolved to no address");
    let socket = if addr.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }.expect("socket");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR");
    socket.set_reuseport(true).expect("SO_REUSEPORT");
    net::on_listener(&socket); // TCP_DEFER_ACCEPT
    socket.bind(addr).expect("could not bind");
    socket.listen(LISTEN_BACKLOG).expect("listen")
}

async fn shutdown_signal() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.expect("failed to install Ctrl+C handler") };
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {} }
    println!("[server] shutting down");
}
