# Load test report: 100,000 users in Docker on the Mac

## Answer
**100,000 concurrent users pass**, measured with the challenge's own scoring tool (`mload -gzip -think-scale 2.5`)
over a 5-minute run (60 s ramp + 4 min hold), every request counted:

| users | req/s | p50 | p95 | p99 | max | errors | verdict |
|---:|---:|---:|---:|---:|---:|---:|---|
| 100,000 | 3,984 | 0.34 ms | **0.94 ms** | **3.96 ms** | 165 ms | **0 of 1,195,105** | **pass** (limits: 500 ms / 1,000 ms / 1 %) |

The server used about a third of one CPU core (31 % on average, 44 % at peak, out of the 4 cores it was given) and
485 MB of memory for 100,000 open connections. That's ~4.9 KB per connection, counting the kernel's socket memory
that Docker charges to the container. **This run didn't find the server's limit.** It shows 100k is comfortable
on 4 cores.

## Setup
Docker Desktop's Linux VM on the Mac (10 CPUs, 7.65 GB RAM), pinned so the parts don't share CPUs:

| container | role | CPUs | notes |
|---|---|---|---|
| `mu-app` | this server (linux/arm64 build, cross-compiled on the Mac with `cargo zigbuild`) | 0–3 | defaults: own HTTP, own Postgres client, 16 connections, batched reads, group commit, own gzip, mimalloc |
| `mu-pg` | Postgres 16, `max_connections=600`, `shared_buffers=1GB` | 4–6 | fresh copy of `feed_seed` every run |
| `mu-lg0..2` | `mload`, 33,333 users each, started together (`-start`), merged with `mload -merge` | 7, 8, 9 | one container = one client IP |

Script: [`docker/run-docker.sh`](docker/run-docker.sh) (`./loadtest/docker/run-docker.sh 100000`).

## Per endpoint (the passing run)

| endpoint | requests | share | failed | p95 | p99 |
|---|---:|---:|---:|---:|---:|
| `GET /feed` | 565,863 | 47.3 % | 0 | 0.97 ms | 3.88 ms |
| `GET /posts/:id` | 541,630 | 45.3 % | 0 | 0.74 ms | 3.69 ms |
| `POST /posts/:id/like` | 77,267 | 6.5 % | 0 | 1.51 ms | 5.66 ms |
| `POST /posts` | 10,345 | 0.9 % | 0 | 1.39 ms | 5.50 ms |

The mix matches the user profile ([PROFILE.md](PROFILE.md): 46 / 46 / 7 / 1 %). The rate, 0.040 req/s per user,
is the profile's 0.0423 averaged over a run that includes the ramp-up.

## Resource use (docker stats every 10 s; 100 % = one core)

| container | CPU avg | CPU peak | memory peak |
|---|---:|---:|---:|
| server (4 cores allowed) | 31 % | 44 % | 485 MB |
| Postgres (3 cores allowed) | 61 % | 80 % | 667 MB (1 GB shared buffers reserved) |
| each `mload` (1 core each) | 12–13 % | 23–49 % | ~1.0 GB |

All three generators stayed well under the 70 % rule, so the client wasn't the limit.

## What went wrong first: the load generator, twice
The first two 100k runs used **one** `mload` container and **failed**, and the failures weren't the server's fault:

| run | generators | ramp | req/s | p95 | p99 | errors | verdict |
|---|---:|---:|---:|---:|---:|---:|---|
| 1 | 1 | 60 s | 3,424 | 12,159 ms | 18,103 ms | 0 | fail |
| 2 | 1 | 120 s | 3,066 | 12,280 ms | 13,166 ms | 0 | fail |
| **3** | **3** | 60 s | **3,984** | **0.94 ms** | **3.96 ms** | 0 | **pass** |

- Both failing runs stalled at **~65,000 open connections** (64,954 and 64,720), even though run 2 opened them half
  as fast. So the problem was a count, not a speed.
- During the stall, `mload` used all 3 of its CPUs (300 %) and skipped its own 5-second reports for up to
  24 s. The server sat at 8–22 % CPU, because requests weren't arriving.
- 65k is roughly the number of client ports one IP has (range 1024–65535). Linux can reuse a port for the other
  server port, but once most ports are taken, finding a free one in `connect()` becomes slow. The generator then
  spent its CPU looking for ports, and requests queued up behind it.
- After all connections were open, both runs went back to ~1 ms p95, the same as run 3.
- **Fix:** three generators, each with its own IP and ~33k connections. That's what the challenge does with
  several machines and server IPs.

Result files: `results/run1-ramp60-*`, `results/run2-ramp120-*`, `results/docker-100000*` (gitignored).

## Caveats
- **One VM, shared hardware.** The server, Postgres and the generators run on one Mac's CPUs and memory, behind a
  virtual network. The challenge uses separate machines (16 vCPU app box, separate Postgres 18 box).
- **arm64, not x86.** The benchmark runs on Intel Xeon. The build has no `target-cpu=native`.
- **Small, warm database.** The seed fits in Postgres's 1 GB of shared buffers. Writes are real rows, but the
  laptop's disk makes commits cheap.
- **One run, not three.** The skill's method asks for 3 holds and the median. With p99 at 4 ms against a 1,000 ms
  limit, the margin is large, but the next level (150k–250k) should get the full treatment.
- **Not the limit.** Going higher needs more memory than the VM's 7.65 GB (each `mload` uses ~30 KB per user)
  and more client IPs.

## Business terms
At 100,000 concurrent users and a visit every ~51 s per user, that's about **7 million visits an hour** at
under 1 ms p95.

---

# Next level: 250,000 users on the same 4 cores, inconclusive (the load generators ran out of CPU)

Same setup with 16 GB of VM memory, connection tracking raised to 1,048,576 (250k connections need it; the
default 262,144 would have overflowed), 8 `mload` containers of 31,250 users sharing CPUs 7–9, and a 90 s ramp +
3.5 min hold.

| users | req/s | p50 | p95 | p99 | max | errors | verdict |
|---:|---:|---:|---:|---:|---:|---:|---|
| 250,000 | 8,423 | 10.5 ms | 6,827 ms | 13,166 ms | 34 s | 0 of 2,531,343 | **fail** |

**This isn't a measurement of the server's limit.** Nothing in the run points at the server:

| (100 % = one core) | allowed | used during the hold | |
|---|---:|---:|---|
| server | 400 % | **100–150 %** | ~1/3 of its 4 cores, idle capacity |
| Postgres | 300 % | 135–234 % | busy, with peaks near its limit |
| 8 `mload`s together | 300 % | **265–287 %** | **saturated** (rule: under 70 %) |

- The load generators cost **~4× more CPU per request than the server** (~315 µs vs ~78 µs). At 250k they needed
  more than the 3 CPUs left for them, so they fell behind. One generator's 5-second report skipped from t=210 s to
  229 s, and then a burst of 2,633 req/s arrived carrying 10–13 s of waiting.
- Latency was the same on every endpoint (p95 5.9–7.3 s for reads and writes alike). That's queueing before
  requests reached the server, not a slow query.
- Throughput fell short too: 8,423 req/s against the ~10,000 that 250k users should make.
- The server still had **0 errors** and used 1.15 GB for 250k connections (~4.7 KB each, the same as at 100k).

**What it would take:** this Mac has 10 CPUs for everything. The server needs 4 (by the rules), Postgres ~2.5 and
the generators ~4.5 (to stay under 70 %), plus the kernel's networking for 500k sockets in one VM. That's more
than 10. The fair 250k test is on separate machines, as the challenge does it.

Result files: `results/run1-lg8-*250000*` (gitignored).

---

# 150,000 users on a 2-core server: pass

To give the load generators enough CPU, the server got **2 cores** instead of 4: server on CPUs 0–1, Postgres
2–4, and 5 `mload`s of 30,000 users on CPUs 5–9 (one each). That's **75,000 users per core**, the same per-core load
as **1.2 million users on 16 cores**, or 300,000 on the challenge's 4 cores. 60 s ramp + 4 min hold.

| users | server cores | req/s | p50 | p95 | p99 | max | errors | verdict |
|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 150,000 | 2 | 5,977 | 0.36 ms | **2.2 ms** | **18.3 ms** | 686 ms | **0 of 1,793,018** | **pass** |

| endpoint | requests | failed | p95 | p99 |
|---|---:|---:|---:|---:|
| `GET /feed` | 849,109 | 0 | 2.16 ms | 17.96 ms |
| `GET /posts/:id` | 812,971 | 0 | 1.93 ms | 18.14 ms |
| `POST /posts/:id/like` | 115,646 | 0 | 3.51 ms | 22.58 ms |
| `POST /posts` | 15,292 | 0 | 3.24 ms | 19.07 ms |

| (100 % = one core) | allowed | average | peak |
|---|---:|---:|---:|
| server | 200 % | **48 %** | 73 % |
| Postgres | 300 % | 95 % | 140 % |
| 5 `mload`s together | 500 % | 84 % | 167 % |

- **This time the measurement is clean:** the generators used 17 % of their CPUs on average (33 % at peak), well
  under the 70 % rule, with no stalls in their 5-second reports.
- **The server used about a quarter of its 2 cores** (0.48 cores on average): ~80 µs of CPU per request, the
  same as at 100k on 4 cores, so the cost per request didn't grow with more connections per core.
- **Memory: 708 MB for 150k connections** (~4.8 KB each, including the kernel's socket memory). It stays flat
  per connection: 4.9 KB at 100k, 4.7 at 250k, 4.8 here.
- p99 is higher than at 100k on 4 cores (18 ms vs 4 ms). Short spikes (p99 up to 274 ms in one 5-second window)
  came with Postgres peaks, and with 2 cores there's less slack to absorb them. That's still 55× under the limit.
- **Caveats:** the same as above (one VM, arm64, warm database, one run). And per-core equivalence isn't proof:
  at 16 cores, Postgres would get 8× this load on its own machine.

Result files: `results/docker-150000*` (gitignored).

---

# 250,000 users on a 2-core server: fail, with the whole VM near its limit

Same split (server 0–1, Postgres 2–4, generators 5–9), with 10 `mload`s of 25,000 users (50,000 each would sit too
close to the 65k port stall) sharing CPUs 5–9, and a 90 s ramp + 3.5 min hold. That's 125,000 users per core
(the per-core load of 2M on 16).

| users | server cores | req/s | p50 | p95 | p99 | max | errors | verdict |
|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 250,000 | 2 | 9,202 | 2.2 ms | 1,376 ms | 2,627 ms | 11.3 s | 0 of 2,786,548 | **fail** |

| (100 % = one core) | allowed | average | peak |
|---|---:|---:|---:|
| server | 200 % | 96 % (48 %) | 147 % (74 %) |
| Postgres | 300 % | 180 % (60 %) | 271 % (90 %) |
| 10 `mload`s together | 500 % | 283 % (57 %) | 461 % (92 %) |
| **all three** | 1,000 % | **559 %** | **~880 %**, plus the kernel's networking for 500k sockets, charged to no container |

- Latency came in **waves**: seconds of p95 at 1–4 s, then back to tens of ms. It was the same on every endpoint
  (p95 1.3–1.4 s), so requests were waiting in a queue rather than one query being slow.
- **No single component was clearly maxed out.** The server peaked at 74 % of its 2 cores, Postgres at 90 %, and
  the generators at 92 % (over the 70 % rule at peaks). Together they used most of the VM's 10 CPUs. In the
  waves, everything was competing for CPU at once.
- The generators' cost jumped from 84 % at 150k to 283 % at 250k (3.4× for 1.7× the users). That fits a VM short
  on CPU: 10 Go runtimes doing garbage collection on ~600 MB heaps each, competing for the same CPUs.
- The server still had **0 errors** and used 1.15 GB (~4.7 KB per connection).

**Conclusion:** on this laptop, the setup tops out **somewhere between 150k and 250k users** with a 2-core server.
This run can't say whether the server, Postgres or the generators would give out first on separate machines. It
also doesn't show the server running out of CPU: it was never above 74 % of its 2 cores.

Result files: `results/run2-2core-*250000*` (gitignored).

---

# 200,000 users on a 2-core server: pass (the highest passing level on this laptop)

Same split (server 0–1, Postgres 2–4, generators 5–9), 8 `mload`s of 25,000 users sharing CPUs 5–9, 90 s ramp +
3.5 min hold. That's **100,000 users per core**: the per-core load of **1.6 million users on 16 cores**, or
400,000 on the challenge's 4 cores.

| users | server cores | req/s | p50 | p95 | p99 | max | errors | verdict |
|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 200,000 | 2 | 7,537 | 0.49 ms | **31.1 ms** | **341.6 ms** | 2.7 s | **0 of 2,261,107** | **pass** |

| endpoint | requests | failed | p95 | p99 |
|---|---:|---:|---:|---:|
| `GET /feed` | 1,073,423 | 0 | 29.5 ms | 338.2 ms |
| `GET /posts/:id` | 1,022,730 | 0 | 30.7 ms | 338.2 ms |
| `POST /posts/:id/like` | 145,557 | 0 | 44.9 ms | 366.2 ms |
| `POST /posts` | 19,397 | 0 | 41.9 ms | 306.2 ms |

| (100 % = one core) | allowed | average | peak |
|---|---:|---:|---:|
| server | 200 % | 75 % (37 %) | 118 % (59 %) |
| Postgres | 300 % | 138 % (46 %) | 209 % (70 %) |
| 8 `mload`s together | 500 % | 185 % (37 %) | 375 % (75 %) |

- **Pass, with a 3× margin on p99** (342 ms against 1,000 ms). Most of the hold had p95 in single or double-digit
  milliseconds; short spikes (p95 up to 1.3 s in one 5-second window near the end) pushed the whole-run p99 up.
- The generators averaged 37 % of their CPUs, peaking at 75 %, just over the 70 % rule at the peak. The measurement
  is mostly clean, but the spikes line up with moments when every container peaked together. So part of the tail is
  the shared VM, not only the server.
- The server averaged 0.75 cores (~100 µs per request, a bit more than the ~80 µs at lower loads) and peaked at
  59 % of its 2 cores. Memory: 940 MB for 200k connections (~4.7 KB each).

## Summary of all Docker runs

| users | server cores | users per core | per-core load equal to | p95 | p99 | errors | verdict |
|---:|---:|---:|---|---:|---:|---:|---|
| 100,000 | 4 | 25,000 | 400k on 16 | 0.94 ms | 3.96 ms | 0 | pass |
| 150,000 | 2 | 75,000 | 1.2M on 16 | 2.2 ms | 18.3 ms | 0 | pass |
| **200,000** | **2** | **100,000** | **1.6M on 16** | **31.1 ms** | **341.6 ms** | 0 | **pass** |
| 250,000 | 2 | 125,000 | 2M on 16 | 1,376 ms | 2,627 ms | 0 | fail (whole VM near its CPU limit) |
| 250,000 | 4 | 62,500 | 1M on 16 | 6,827 ms | 13,166 ms | 0 | inconclusive (generators saturated) |

**The laptop limit: 200,000 users on a 2-core server.** The 250k fail is the shared laptop running out of CPU, not
clearly the server. Not a single request failed in any run.
