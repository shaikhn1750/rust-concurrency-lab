# Optimization TODO

Every optimization planned or worth trying, roughly in the order to do them. When one is done: tick it, run
`test/run.sh` (42/42), measure (memory probe + 10k-user `mload`), and write it up in [JOURNAL.md](JOURNAL.md)
with an analogy and the before/after numbers.

"Used by" is how many times the technique appears across the leaderboard and other submissions' READMEs.

## Done
- [x] **SO_REUSEPORT:** one listening socket per core per port
- [x] **Own HTTP/1.1 layer** instead of hyper + axum: shared per-thread read buffer, idle connections hold no
      buffer (27.4 KB → 1.4 KB per connection)

## 1. Quick wins (a few lines each, current code)
- [x] **Turn off `test_before_acquire`** in the sqlx pool: removes one wasted Postgres round trip per request
      (+15% req/s at 1 user, +26% at 64 users, −22% server CPU per request, *local*)
- [x] **Cheaper gzip now:** stop building a new compressor per response, only compress bodies worth it
      (≥ 1 KB), compress straight into the response buffer (done as part of the own encoder below)
- [x] **mimalloc** as the global allocator (feature `mimalloc`, default on): −3% server CPU per request,
      +0.3 KB memory per connection (*local*, macOS allocator); re-check against glibc on Linux
- [x] **`TCP_DEFER_ACCEPT`** on the listeners (`TCP_DEFER_ACCEPT=<s>`, default 5, Linux only): implemented and
      tested on macOS (no-op there); **effect still to measure on Linux** · used by 23
- [x] **Turn off `TCP_QUICKACK`** (`TCP_QUICKACK=accept` default, `read` = after every read, `on`; Linux only):
      implemented; **effect still to measure on Linux** (`nstat` TcpOutSegs per request) · used by 16
- [x] **TCP keep-alive probes:** already off (nothing sets `SO_KEEPALIVE`); confirm with `ss -o` on Linux
- [x] ~~**`panic = "abort"`**~~ **decided against:** today a panic only kills one connection's task; with abort
      it kills the whole server, and a crashed server isn't restarted. Tiny gain, run-losing risk

## 2. Cut CPU per request
- [ ] **Typed JWT claims:** decode into a struct instead of `serde_json::Value`
- [ ] **Precomputed JWT HMAC state:** hash the key's inner/outer pads once per thread and reuse that state,
      still verifying every token (allowed: it caches the key's setup, not any token's result) · used by several
- [x] **Hand-written JSON** for feed, post, create and like responses (straight from Postgres row bytes, done with
      the own Postgres client); health and error bodies still use serde (rare)
- [x] **Fast timestamp formatting:** from the binary `timestamptz` with integer math, truncated to ms (checked
      against chrono on 20,000 random values)
- [x] **Fast integer formatting** with `itoa`
- [ ] **Reuse response buffers per thread** instead of allocating a `Vec` for every response
- [ ] **`writev` / `sendmsg`:** send headers and body in one call without copying them into one buffer · used by 2–4

## 3. Own gzip (planned section)
- [x] **libdeflate** instead of flate2: measured and kept as `GZIP=libdeflate` (12.3 µs per feed vs 28.1 µs);
      the own encoder beat it, so it isn't the default · libdeflate 101, ISA-L 82, zlib-ng 9
- [x] **Own encoder with custom Huffman tables** trained on the API's JSON: 2.8 µs per feed (10× faster than
      before), −23% server CPU per request · used by 3
- [ ] ISA-L (AVX-512 on the benchmark's Xeon 8260): only worth trying if gzip shows up in a Linux profile again
- [ ] Lazy matching / a second hash candidate in the own encoder: smaller output (872 B vs libdeflate's 752 B)
      for a little more CPU, if the network turns out to matter

## 4. Own Postgres wire code (planned section)
- [x] **Hand-written Postgres protocol client** (`src/pg.rs`, `DB_DRIVER=own` default, `sqlx` for A/B): SCRAM-SHA-256,
      the 5 statements prepared once per connection, one task per connection writing everything queued in
      one write (each query keeps its own Sync). Server CPU per request **~113 → ~39 µs (−65%)**, req/s +50%
      (*local*, 64 users)
- [x] **Binary parameters and result rows:** `int8` as 8 bytes, `timestamptz` as µs · used by 11
- [x] **Copy row bytes straight into the JSON output** (no `String` per column)
- [x] **Separate read and write connections** (`DB_WRITE_CONNS`): implemented, **default off**. Locally it measured
      worse (p99 54–65 ms vs 24–30 ms at 256 users). Re-check on Linux where the database has its own cores · used by 8
- [ ] **DB connections per thread** (today: one shared pool of 16, `DB_CONNS`); comes with thread per core

## 5. Batched reads (planned section)
- [x] **Prepared reads batched under one Sync** (`DB_READ_SYNC=batch` default, `each` for A/B): the reads of a
      round trip share one `Sync`, replies split by `CommandComplete`, skipped reads retried after an error.
      Locally batches are small (1.4–3.7 queries per round trip with 16 connections): +1–2.5% req/s, −4.5%
      Postgres CPU; with a real queue (46 per round trip) **+9% req/s** (*local*)
- [ ] **Bigger batches on purpose:** a short collection window (e.g. 0.5–2 ms, like the top entries' "2 ms pass")
      or fewer connections, so batches stay large even when the database answers fast. Trade-off: latency.
      Measure on Linux, where round trips are longer and batches naturally bigger

## 6. Group commit (planned section)
- [x] **Group-commit writes** (`DB_WRITE_SYNC=group` default, `each` for A/B): the writes of a round trip run under
      one `Sync` = one implicit transaction = one commit; answered only after the group's `ReadyForQuery`
      confirms it. A failing write gets its error, the rest of the rolled-back group is retried; class-40
      errors retry everything (max 5 attempts). **Locally neutral**: groups are 1.2–1.9 writes per commit and
      laptop commits are cheap; to measure on Linux with a real disk
- [x] **Fix: innocent writes no longer use up attempts.** A group with several failing writes (likes on missing
      posts) needs one round per failing write; the others were charged an attempt each round and gave up after
      5. Now only class-40 errors count (found by the pipelining test)

## 6b. Pipelining across batches
- [x] **Pipelining** (`DB_PIPELINE=N` batches in flight per connection; sender and receiver halves): built and
      tested (42/42, a 600-query single-connection integration test, connection-kill recovery). **Off by default
      (depth 1):** with a busy Postgres, waiting builds ~11-query batches vs ~1.3 with pipelining, and big batches
      win (32.7k vs 30.4k req/s, p99 21 vs 29 ms at depth 16). Only helps p99 at light load (−18 % with 1 ms
      delay). `loadtest/docker/pipeline-ab.sh`
- [ ] **Adaptive pipelining:** send early when the queue is short, wait when it's long (pairs with "bigger
      batches on purpose"); measure on separate machines

## 7. Event loop and threads
- [ ] **Thread per core with no work stealing:** each thread owns its listeners, connections and DB connections
- [ ] **Raw epoll (or io_uring) loop** instead of tokio · most top entries
- [ ] **io_uring multishot accept/recv + provided buffers:** the kernel keeps delivering into a shared buffer
      pool · used by 18
- [ ] **A "2 ms pass" loop:** parse, query and respond for everything that arrived in one pass · top 5
- [ ] **Slab of connection state:** connection state in a preallocated array, not one heap task per connection
- [ ] **`accept4` / batched accepts:** accept many connections per wakeup, already non-blocking · used by 6

## 8. Memory at a million connections
- [ ] **Smaller kernel socket buffers** (`SO_SNDBUF` / `SO_RCVBUF`): the next memory wall after our 1.4 KB
- [ ] **Measure kernel memory per socket** on Linux (`/proc/net/sockstat`, `ss -tm`) at 100k+ connections.
      First number from the Docker run: ~4.9 KB per connection in total (process + kernel, cgroup memory) vs
      ~1.2 KB for the process alone, so the kernel is now the bigger part

## 9. Behaviour under overload
- [ ] **Newest-first backlog order:** under overload serve the newest requests first, to keep p99 under 1 s · used by 1

## 10. Build
- [ ] **PGO (profile-guided optimization):** build, run a training load, rebuild with the profile · used by 2

## 11. Measure on real hardware
- [x] **100,000 users in Docker on the Mac** (server 4 CPUs, Postgres 3, `mload` 3 × 1 CPU): **pass**, p95 0.94 ms,
      p99 3.96 ms, 0 errors, ~1/3 core, 485 MB. See [loadtest/REPORT.md](loadtest/REPORT.md). Needed 3 load
      generators: one stalls at ~65k connections (client ports)
- [x] **250k in Docker** (16 GB VM, conntrack 1M, 8 generators): **inconclusive**. Generators saturated (265–287 % of 3
      CPUs) while the server used 1–1.5 of 4 cores; p95 6.8 s, 0 errors. The Mac's 10 CPUs can't fit server + Postgres + enough generators
- [x] **150k on a 2-core server** (Postgres 3 CPUs, 5 generators): **pass**, p95 2.2 ms, p99 18.3 ms, 0 errors; server
      0.48 of 2 cores. 75k users per core = the per-core load of 1.2M on 16
- [x] **250k on a 2-core server** (10 generators): **fail**, p95 1.4 s, p99 2.6 s, 0 errors. Server peak 74 % of 2 cores, Postgres
      90 %, generators 92 %: the VM's 10 CPUs were the limit, not clearly the server. Laptop ceiling: 150k–250k
- [x] **200k on a 2-core server** (8 generators): **pass**, p95 31 ms, p99 342 ms, 0 errors; server peak 59 % of 2 cores.
      100k users per core = the per-core load of 1.6M on 16. Highest passing level on the laptop
- [ ] **Linux box like the benchmark** (16 vCPU / 32 GB, e.g. Synteq), Postgres on its own machine, `mload` from
      separate machines
- [ ] **Profile with `perf` / flamegraph** before and after the big steps
- [ ] **Find the real limit on 4 cores** (the ranked score) and compare it with the leaderboard
