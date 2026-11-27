# rust-concurrency-lab

A lab for testing how many concurrent users one server can hold, and improving its system design step by step.
The subject is a small Twitter-like feed API in Rust (5 endpoints, Postgres). Each change was load-tested
before and after; the result so far is **200,000 concurrent users on 2 CPU cores** with zero errors, through
an own HTTP/1.1 layer, an own gzip encoder and an own Postgres wire-protocol client (batched reads, group
commit, optional pipelining). Built for the
[Million Users Challenge](https://github.com/arjaythedev/million-users-challenge).

- [JOURNAL.md](JOURNAL.md): every optimization, why it works (with an analogy) and the numbers before and after
- [loadtest/REPORT.md](loadtest/REPORT.md): the load tests (100k to 250k users in Docker) and where it broke
- [TODO.md](TODO.md): what's done and what's next

**Standalone repo notes**

- `schema.sql` is the challenge's database schema (MIT), copied here so the server can run on its own.
- The seed data (`seed/make-seed.sh`, `seed/tokens.json`), the API test suite (`test/run.sh`) and the load
  generator (`bench/mload`) live in the challenge repo. The load-test scripts look for it next to this folder
  (`../million-users-challenge`); set `CHALLENGE_DIR=/path/to/checkout` if it's elsewhere.
- Postgres integration tests run when `TEST_DATABASE_URL` points at a seeded database:
  `TEST_DATABASE_URL=postgres://user@localhost:5432/feed_test cargo test`

## Origin

Starting point: a copy of [`examples/rust`](https://github.com/arjaythedev/million-users-challenge/tree/main/examples/rust) (axum + SQLx, 413,000 users on 16 cores in the
video). See that folder's README for the baseline settings and why each was chosen.

| | |
|---|---|
| Language | Rust 1.94.0 (edition 2024) |
| HTTP | hand-written HTTP/1.1 ([`src/http.rs`](src/http.rs)) on tokio (multi-thread runtime), httparse 1.10 for parsing |
| gzip | own encoder ([`src/gzip.rs`](src/gzip.rs)), crc32fast 1.5 for the checksum; libdeflater 1.26 and flate2 1.1 selectable with `GZIP=` for A/B |
| Postgres driver | own client ([`src/pg.rs`](src/pg.rs)): wire protocol 3.0, SCRAM-SHA-256 (hmac 0.12 + sha2 0.10), binary rows; SQLx 0.9 selectable with `DB_DRIVER=sqlx` |
| JWT | jsonwebtoken 11 (`rust_crypto` backend), HS256 only |

## Running

```bash
sudo ./install.sh   # build-essential + curl if missing, Rust 1.94.0 in /opt/twelve-rust
./build.sh          # cargo build --release --locked (target-cpu=native)
DATABASE_URL=postgres://user:pass@host:5432/db JWT_SECRET=million-users-challenge \
  HOST=0.0.0.0 PORT=80 EXTRA_PORT=81 ./start.sh
```

## Optimizations

Each change goes here with what it did to the measured numbers.

| Change | Why | Measured |
|---|---|---|
| `SO_REUSEPORT`: one listening socket per core per port (`LISTENERS` env var overrides, `1` = the old single listener), each with its own `axum::serve` accept loop on the shared tokio runtime | The kernel spreads new connections over several accept queues instead of one per port, so accepting during the ramp isn't funnelled through a single socket and accept loop | Local (macOS, 12 cores, 10k users): `req/s=419 p95=5.6ms p99=9.2ms err=0%`, same as before (`p95=5.1ms p99=8.3ms`) within noise. macOS doesn't balance `SO_REUSEPORT` the way Linux does, so the real effect has to be measured on Linux under heavy ramp |
| Own HTTP/1.1 instead of hyper + axum + tower-http ([`src/http.rs`](src/http.rs), [`src/routes.rs`](src/routes.rs)): a connection task holds no buffer while idle and waits for `readable()`; bytes are read into a 64 KB buffer shared by all connections on the worker thread, parsed with `httparse`, routed with a `match`; the handler future is boxed so it exists only while a request is in flight; the response (headers + body, gzipped with flate2 level 6 like tower-http's default, bodies ≥ 32 bytes) is written in one buffer. Supports keep-alive, pipelining, requests split over reads, `Connection: close`, HTTP/1.0 | hyper kept a 16 KB read + 8 KB write buffer per connection for its whole life: ~27 GB at 1M users on a 32 GB box | Memory per keep-alive connection after requests (5,000 conns, local): **27.4 KB → 1.4 KB**. RSS at 10k users under load: **284 MB → 24 MB**. 10k-user load test: `req/s=419 p95=5.2ms p99=7.4ms err=0%` (same as before). Tests 42/42 |
| sqlx `test_before_acquire(false)` (`DB_TEST_BEFORE_ACQUIRE=1` turns it back on for A/B) | The default pings every pooled connection (`Sync` → `ReadyForQuery`) before handing it out: a full extra Postgres round trip on every request. A dead connection instead fails its next query (one 500) and sqlx closes it | Local A/B, closed loop, 30 s, 2 runs each: 1 user **5,160 → 5,934 req/s (+15%)**; 64 users **19,010 → 23,990 req/s (+26%)**. Server CPU per request (64 users) **204 → 160 µs (−22%)**, Postgres **258 → 233 µs (−10%)**. 10k-user test: `p95=5.6ms p99=8.3ms err=0%`. Tests 42/42 |
| Own gzip ([`src/gzip.rs`](src/gzip.rs)): only bodies ≥ 1 KB (`GZIP_MIN`; in practice the feed), greedy LZ77 with one hash candidate per position and a per-thread hash table that is never cleared (running base offset), one deflate block with Huffman codes **trained once at startup on synthetic feed-shaped JSON** (tree header precomputed; every symbol keeps a code), written straight into the response buffer behind reserved header room. `GZIP=own-fixed\|libdeflate\|flate2\|off` for A/B | Before: a new flate2 level-6 encoder (~300 KB of tables) per response, every body ≥ 32 B compressed (a 52 B like response grew to 64 B), and the result copied once more behind the headers | Feed under load (3,564 B): **28.1 µs → 2.8 µs** (10×), 714 → 872 B; libdeflate L1 reused: 12.3 µs, 752 B; fixed codes: 2.8 µs, 944 B. Server CPU per request (64 users, closed loop): **~150 → ~116 µs (−23%)** (libdeflate ~121). Unit tests round-trip both tables through libdeflate (empty to 100 KB, random, Unicode). Tests 42/42 |
| mimalloc as the global allocator (Cargo feature `mimalloc`, default on; `--no-default-features` = system allocator) | ~dozens of small allocations per request, often freed on another thread (tokio moves tasks) | Local A/B, 64 users, 3 runs: server CPU per request **111/112/117 → 108/108/114 µs (−3%)**. Memory per connection after requests **1.2 → 1.5 KB** (macOS allocator as the baseline; to re-check against glibc on Linux) |
| `TCP_DEFER_ACCEPT` on listeners (`TCP_DEFER_ACCEPT=<s>`, default 5, `0` = off) and `TCP_QUICKACK` off on connections (`TCP_QUICKACK=accept` default, `read` = re-set after every read, `on`), in [`src/net.rs`](src/net.rs), Linux only | Defer: a connection is handed over only once its request has arrived (no wakeup for an empty socket). Quick-ACK off: the ACK rides in the response packet instead of its own packet | No-ops on macOS (tests 42/42 and edge cases pass there). Effect to be measured on Linux |
| TCP keep-alive probes | Probes on a million idle connections would be wasted packets (Go's default 15 s probes were part of why its example scored 248k) | Already off: nothing sets `SO_KEEPALIVE` |
| Own Postgres client ([`src/pg.rs`](src/pg.rs), `DB_DRIVER=own` default; `DB_DRIVER=sqlx` for A/B) + JSON straight from row bytes ([`src/json.rs`](src/json.rs)): SCRAM-SHA-256 login, the 5 statements prepared once per connection, `DB_CONNS` connections (default 16), one task per connection that writes every queued query's `Bind`/`Execute`/`Sync` in one write and answers each at its `ReadyForQuery`; binary parameters and results; reconnects after a lost connection | sqlx per request: shared pool lock, statement-cache lookup, one round trip per query, a `String` per text column, chrono + serde for the JSON | Local A/B (64 users, closed loop, 2 runs): server CPU per request **~113 → ~39 µs (−65%)**, Postgres CPU **~219 → ~170 µs**, req/s **~25,700 → ~38,900 (+51%)**; 256 users: 24,500 → 40,700 req/s. Memory per connection 1.5 → 1.2 KB. Tests 42/42 on both drivers and as a SCRAM user; unit tests: RFC 7677 SCRAM vector, timestamps vs chrono, strings vs serde_json |
| Reads batched under one `Sync` (`DB_READ_SYNC=batch` default; `each` for A/B), in [`src/pg.rs`](src/pg.rs): per round trip, all reads as `Bind`/`Execute` pairs + one `Sync`, each reply split at its `CommandComplete`; writes keep a `Sync` each. If a read in the group fails, the reads Postgres skipped are queued again. `DB_STATS=1` logs queries per round trip and per `Sync` | With a `Sync` per query, Postgres ends a transaction, flushes its output (a `send()`) and sends `ReadyForQuery` for every query | Local, 16 connections: batches are small on loopback (1.4 queries per round trip at 64 users, 3.7 at 256): +1% / +2.5% req/s, Postgres CPU 159 → 152 µs at 256 users. With a real queue (4 connections, 46 queries per round trip): 10 queries per `Sync`, **38,384 → 41,993 req/s (+9%)**. Tests 42/42 in both modes; integration test: a failing read in a group (SQLSTATE 22012) gets its error, the skipped reads are retried and succeed |
| Group commit (`DB_WRITE_SYNC=group` default; `each` for A/B), in [`src/pg.rs`](src/pg.rs): the writes of a round trip run under one `Sync`, i.e. one implicit transaction and **one commit**; every write is answered only after the group's `ReadyForQuery` reports the commit (status idle). If one write fails (23503), the group is rolled back: that write gets its error, the others are sent again; SQLSTATE class 40 retries the whole group (max 5 attempts). Optional dedicated write connections (`DB_WRITE_CONNS`, default 0) | With `synchronous_commit=on` (the box's setting) every commit waits for a WAL flush; one commit per group shares that flush | Locally **neutral**: 1.2–1.9 writes per commit (writes are ~8% of traffic, laptop commits are cheap, and Postgres already shares flushes between concurrent commits). 256 users, shared connections, 3 runs: 44,447 vs 44,689 req/s. Dedicated write connections measured worse (p99 54–65 vs 24–30 ms), so they're off by default. Tests 42/42 in three configurations; integration test: one bad like rolls back its group, nothing is visible, the other writes commit on retry |
| Not done: `panic = "abort"` | A panic today kills one connection's task; with abort it would kill the server, which isn't restarted | – |
