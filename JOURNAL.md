# Optimization journal: taking a Rust server toward a million users

Raw material for the article. Each step records **what** changed, **why**, a **real-world analogy**, and the
**numbers measured** before and after. The full list of planned and possible optimizations is in
[TODO.md](TODO.md). Numbers marked *local* were measured on a MacBook (12 cores, Postgres 17
on the same machine). They show direction and memory, not the final benchmark score. That has to come from a
Linux box like the challenge's (16 vCPU, 32 GB, Postgres on a separate machine).

---

## The challenge in one paragraph

[The Million Users Challenge](https://github.com/arjaythedev/million-users-challenge): build a small Twitter-like feed API (5 endpoints, Postgres
behind it) and see how many simulated users one server can hold. Each user keeps its own connection open and
loads a page about every 24 seconds, so **1,000,000 users ≈ 1,000,000 open connections and ≈ 42,000 requests per
second**. A run passes if p95 latency < 500 ms, p99 < 1 s and errors < 1%. The rules forbid the shortcuts:
no caching, every token verified on every request, every write committed before responding, and the exact same
SQL queries.

> Wording for the article: it's "a million **users**" (concurrent connections), not "a million requests".
> The hard part is holding a million connections open at once while answering ~42k requests per second.

**The bar to beat:** the challenge author benchmarked six popular frameworks set up the normal way. The best
(C# ASP.NET Core) held 665,000 users on 16 cores. None reached a million. The Rust one (axum + SQLx) held
413,000 on 16 cores and just **114,000 on 4 cores**. The best entries hold 1,000,000 on 16 cores (the cap)
and ~1.45 million on 4 cores.

---

## Step 0: Baseline (axum + SQLx, the "normal way")

**Setup:** the challenge's Rust example, copied unchanged: axum 0.8 on tokio, the sqlx Postgres pool,
jsonwebtoken, tower-http gzip.

**How a request flowed:** socket → hyper parses HTTP → axum router → extractors (auth, id, JSON body) →
handler → sqlx takes a pool connection (plus an "are you alive?" round trip) → one query → rows into structs →
serde to JSON → a fresh gzip encoder → hyper writes the response.

**Measured (*local*, 5,000 keep-alive connections, server RSS):**

| Stage | Server memory | Per connection |
|---|---:|---:|
| Startup | 7.4 MB | – |
| Connections accepted, no request yet | 15.5 MB | 1.7 KB |
| After each connection served one request | 141 MB | **27.4 KB** |
| Postgres pool grown to 96 connections | +15.6 MB | ~160 KB per DB connection |

10k-user load test (*local*): `req/s=419 p95=5.1ms p99=8.3ms err=0%`, server RSS 284 MB.

**The finding:** after its first request, every connection keeps ~27 KB: hyper's 16 KB read buffer, its 8 KB
write buffer and ~2 KB of state, **even while the user is idle**. At a million users that's **~27 GB on a
32 GB machine**. The server runs out of memory long before it runs out of CPU.

> **Analogy (hotel):** every guest gets a personal room-service tray, notepad and menu, kept in their room
> the whole stay, even while they sleep. With a million guests the hotel runs out of storage space for trays,
> though most of them sit unused at any moment.

---

## Step 1: SO_REUSEPORT (one listening socket per core)

**What changed:** instead of one listening socket per port, the server opens **one socket per CPU core per
port** (16 × 2 = 32 on the benchmark box), all on the same port, using the Linux socket option `SO_REUSEPORT`.
The kernel spreads new connections across them, and each socket has its own accept queue and accept loop.

**Why:** with a single socket, every new connection goes through one queue and one accept loop. During the
ramp (up to ~3,300 new connections per second) that single point is a bottleneck and a point of contention
between threads.

> **Analogy (restaurant):** before, the restaurant had **one front door** and all 16 waiters crowded around it
> to seat guests. With `SO_REUSEPORT`, **each waiter gets their own door**, and a host outside (the kernel) sends
> each arriving guest to a door, spreading them evenly. No crowding at one entrance.
>
> Extended version, for explaining "thread per core": in the fully optimized design each waiter also
> **serves only the guests who came through their own door**, start to finish, and has their own lane to the
> kitchen. Waiters never coordinate, so there's no bumping into each other and no handoffs. The tokio default
> (work stealing) is the opposite: any free waiter grabs any table. That's flexible, but every handoff costs
> a little, and at a million guests it adds up.

**Code:** `socket.set_reuseport(true)` in `bind()`, plus a loop binding `LISTENERS` (default: core count)
sockets per port. About 15 lines.

**Measured (*local*):** 10k users, `p95=5.6ms p99=9.2ms err=0%`, the same as before within noise. That's
expected: there's no accept pressure at 10k users, and macOS doesn't load-balance `SO_REUSEPORT` the way Linux
does. The benefit shows during a heavy ramp on Linux, and the change sets up the later thread-per-core design.

**Lesson for the article:** not every famous optimization shows up in every measurement. Know which
bottleneck it targets, and measure under the load that stresses that bottleneck.

---

## Step 2: Our own HTTP/1.1 layer (replacing hyper + axum)

**What changed:** hyper, axum and tower-http were removed. About 280 lines of our own HTTP code replaced them:

1. One small task per connection, which **holds no buffer while idle** and just waits until the socket has
   data.
2. When data arrives, it's read into a **64 KB buffer shared by all connections on that thread**, so one
   buffer serves tens of thousands of connections.
3. A zero-allocation parser (`httparse`) reads the request line and headers. Only what the route needs is
   kept (the auth header only on write routes, the body only on `POST /posts`).
4. Routing is a plain `match` on method and path.
5. The handler's state is boxed, so it takes memory only while a request is being processed.
6. The response (headers + body, gzipped) is written as one buffer.

Still supported: keep-alive, pipelining, requests split across packets, `Connection: close`, HTTP/1.0.

**Why:** a general-purpose framework has to handle everything (HTTP/2, streaming bodies, middleware). Our API
needs 5 routes over HTTP/1.1. Giving up the generality is what lets idle connections cost almost nothing.

> **Analogy (hotel, continued):** instead of a tray, notepad and menu in every room, each floor has
> **one shared room-service cart**. A guest who wants something gets the cart for a minute, then it moves on
> to the next guest. Rooms now hold nothing but the guest, and the hotel can take 20× more guests in the
> same building.
>
> Alternative (restaurant): instead of giving every table its own waiter's notepad to keep all evening,
> the waiter carries **one notepad**, writes the order, hands it to the kitchen, and the table keeps nothing.

**Measured (*local*, same 5,000-connection probe):**

| | Before (hyper/axum) | After (own HTTP) |
|---|---:|---:|
| Memory per keep-alive connection, after requests | 27.4 KB | **1.4 KB** |
| Memory per just-accepted connection | 1.7 KB | 1.0 KB |
| Server RSS at 10k users under load | 284 MB | **24 MB** |
| Memory at 1M users (extrapolated) | ~27 GB | **~1.4 GB** |
| 10k-user load test | p95 5.1 ms, p99 8.3 ms | p95 5.2 ms, p99 7.4 ms |

All 42 challenge tests still pass, and 9 extra HTTP edge-case checks pass too.

**Lesson for the article:** memory per idle connection, not requests per second, is what decides whether
you can hold a million users. A 20× memory cut changed the server from "can't fit a million" to "a million
fits in under 2 GB of app memory".

**Caveat to mention:** the kernel also uses memory per TCP socket (send/receive buffers), roughly 1–4 KB each
when idle. That isn't in the server's RSS, but it counts against the 32 GB box and becomes the next limit.

---

## Step 3: Stop asking "are you alive?" before every query (`test_before_acquire` off)

**What changed:** one line on the sqlx pool, `.test_before_acquire(false)`. (`DB_TEST_BEFORE_ACQUIRE=1` turns
the old behaviour back on, so both can be measured with the same binary.)

**Why:** by default, every time a request takes a connection from the pool, sqlx first checks that the
connection still works. It sends Postgres a tiny `Sync` message and waits for `ReadyForQuery`. That's a full
network round trip that does no useful work, on **every request**, before the real query even starts:

```
before:  take connection → [Sync → ← ReadyForQuery] → [query → ← rows] → respond     (2 round trips)
after:   take connection → [query → ← rows] → respond                                (1 round trip)
```

The check is a safety net for general apps (Postgres restarted, the network dropped an idle connection).
Here the database is stable, and a connection that does die just fails its next query: that one request
gets a 500, sqlx closes the connection, and the rest carry on. One rare error is a far better trade than an
extra round trip on all 42,000 requests per second.

> **Analogy (restaurant):** before taking each order to the kitchen, the waiter **phones the kitchen to ask
> "are you still open?"**, waits for "yes", and only then walks the order over. The kitchen has been open
> all night and will stay open, so half the waiter's trips are phone calls that say nothing new.
> Turning the check off means: just walk the order over, and if one day the kitchen really is closed, you
> find out from that one order.

**Measured (*local* A/B, same binary, closed-loop `mload` with no think time, 30 s, each run twice with
near-identical results):**

| | Check on (default) | Check off | Change |
|---|---:|---:|---:|
| Throughput, 1 user (pure latency) | 5,160 req/s | 5,934 req/s | **+15%** |
| Avg time per request, 1 user | 194 µs | 169 µs | −25 µs (one loopback round trip) |
| Throughput, 64 concurrent users | 19,010 req/s | 23,990 req/s | **+26%** |
| Server CPU per request (64 users) | 204 µs | 160 µs | **−22%** |
| Postgres CPU per request (64 users) | 258 µs | 233 µs | −10% |
| Standard 10k-user test | p95 5.2 ms | p95 5.6 ms, p99 8.3 ms | same (idle-time bound) |

**Why the real gain is bigger than this:** these numbers are on loopback, where a round trip costs ~25 µs.
On the benchmark, Postgres is on another machine and a round trip costs roughly 100–500 µs, so the check
nearly doubled the time each request held a DB connection. The CPU saving (no extra message to send, no
extra reply to read, no extra wakeup) shows up on both machines.

**Lesson for the article:** read your library's defaults. The safest general-purpose setting can double
the work in a hot path. One line, a quarter less CPU per request.

---

## Step 4: Gzip, from "build a new stove per dish" to our own encoder

gzip is **packing a parcel before shipping it**: smaller parcels are cheaper to ship (network), but packing
takes the packer's time (CPU). The old code wasted packing effort in four ways. Each fix gets its own
analogy below.

**Before:** every response body of 32 bytes or more went through a **brand-new** flate2 compressor at level 6.
That allocated and zeroed ~300 KB of tables, compressed into a new buffer, and then copied the result once
more behind the HTTP headers.

**Real response sizes** (measured on this API):

| Response | Raw | gzip level 1 | gzip level 6 (before) |
|---|---:|---:|---:|
| `GET /feed` (20 posts, ~50% of traffic) | 5,102 B | 1,972 B | 1,876 B |
| `GET /posts/:id` (~40%) | 293 B | 243 B | 243 B |
| Like response | 52 B | **64 B (bigger!)** | 64 B |

### 4a. Don't gift-wrap a postcard: only compress what's worth it
A 52-byte like response came out of gzip as **64 bytes**: the 18-byte gzip header and trailer outweigh any
saving on tiny inputs. Now only bodies of **1 KB or more** are compressed (`GZIP_MIN`), which in practice
means only the feed.

> **Analogy:** a shop that puts a **postcard in a gift box with bubble wrap**. The package is now bigger than
> the postcard, and someone spent time wrapping it. Just mail the postcard.

### 4b. Don't build a new stove for every dish: keep the compressor's state per thread
Each thread now keeps its compressor state (the hash table of recent byte sequences) for good. It isn't even
cleared between responses: positions are stored with a running offset, so entries from an earlier response
are simply "out of range". (That's the compressor's scratch space, not data: nothing from one response can
end up in another, and the unit tests check it.)

> **Analogy:** a cook who **builds a brand-new stove for every dish**, cooks one omelette, then throws the
> stove away. Give each cook one stove and just keep cooking.

### 4c. Pack straight into the delivery box: no extra copy
The response buffer reserves 192 bytes at the front. The compressed body is written right after that space,
and the headers are filled in **last**, right-aligned against the body, once the final `Content-Length` is
known. The compressed bytes are never copied.

> **Analogy:** instead of packing into one box and then **repacking into the delivery box** because the
> address label must go on top, leave room for the label and pack straight into the delivery box.

### 4d. A better packing machine, then our own: libdeflate vs a hand-written encoder
First, a faster library: **libdeflate level 1**, reused per thread, packs the feed in 12.3 µs instead of 28.1 µs.

Then our own encoder ([`src/gzip.rs`](src/gzip.rs), ~300 lines plus tests):
- **LZ77:** for each position, look up the last place the same 4 bytes appeared (one hash-table candidate)
  and, if it really matches, emit "copy N bytes from D back". Greedy, no searching for a better match.
- **One deflate block with Huffman codes that never change.** A normal compressor works out a custom
  shorthand for each response and ships it inside the response. We work it out **once at startup**.

> **Analogy (the shorthand):** a secretary who writes a **new shorthand dictionary for every letter** and
> staples it to the letter. Since every letter is a similar memo, design one good shorthand once and reuse it.

Two shorthand tables, both selectable:
- **Fixed codes** (built into the deflate standard, no dictionary to send at all): the fastest to set up.
- **Trained codes:** at startup, run the matcher over synthetic feed-shaped JSON (fake usernames,
  timestamps, load-test-style posts, never database data), count which symbols occur, and build optimal
  Huffman codes for them, limited to 15 bits. Every symbol keeps at least a short-ish code, so *any* input
  still encodes correctly; only the ratio depends on the training. The dictionary header is precomputed
  bytes, copied into each response as-is.

> **Note for the article:** this isn't caching, which the rules forbid. The *data* is compressed fresh on every
> request; only the *encoding scheme* is reused, like reusing a language, not a sentence.

**Measured: compressor speed and size on real bodies** (Rust release build, 20,000 iterations each):

| Compressor | Seed feed 5,102 B | Feed under load 3,564 B |
|---|---:|---:|
| flate2 level 6, new per response (**before**) | 1,873 B · 44.7 µs | 714 B · 28.1 µs |
| flate2 level 1, new per response | 2,121 B · 24.2 µs | 767 B · 17.1 µs |
| flate2 level 1, reused | 2,121 B · 19.4 µs | 767 B · 10.7 µs |
| libdeflate level 1, reused | 1,901 B · 16.0 µs | 752 B · 12.3 µs |
| libdeflate level 6, reused | 1,866 B · 29.3 µs | 709 B · 20.8 µs |
| own encoder, fixed codes | 2,424 B · 6.8 µs | 944 B · 2.8 µs |
| **own encoder, trained codes (default)** | **2,089 B · 6.8 µs** | **872 B · 2.8 µs** |

On the feed under load, our encoder is **10× faster than before** and 4× faster than libdeflate, for ~20%
bigger output (872 vs 714 bytes). Training the codes cut the size 8% versus the fixed codes, at the same speed.

**Measured: whole server, local A/B** (64 users, no think time, 30 s, 2 runs each):

| | Server CPU per request | Req/s |
|---|---:|---:|
| Before (flate2 L6, new per response, every body ≥ 32 B) | ~150 µs | ~23,800 |
| libdeflate L1 reused, bodies ≥ 1 KB | ~121 µs | ~24,400 |
| **Own encoder, trained codes, bodies ≥ 1 KB** | **~116 µs (−23%)** | ~24,600 |

Throughput hardly moves because the laptop is saturated (Postgres, the load generator and the server share
12 cores). Server CPU per request is the honest metric, and that's what decides how many users fit on 4 cores.
Standard 10k-user test: `p95=5.1ms p99=8.3ms err=0%`. All 42 tests pass, and the unit tests round-trip both code
tables through libdeflate's decoder (empty to 100 KB, random bytes, long runs, Unicode).

**Is ~20% bigger output a problem?** At 1M users the feed is ~21,000 responses per second: 872 B × 21k ≈
18 MB/s, versus 15 MB/s with level 6. That's a rounding error next to the CPU saved. (Shipping uncompressed,
5.1 KB, would be ~107 MB/s.)

**Lessons for the article:**
1. Measure before choosing a library: the "obviously fast" library (libdeflate) lost to 300 lines specialized
   for one kind of input.
2. Specialization is the trick: we only ever compress small JSON of one shape, so we skip everything a
   general compressor must do per call: allocate, search harder, build trees.
3. Even after a 10× faster gzip, the server still spends ~116 µs per request. gzip went from ~23% of the CPU
   (the 34 µs it saved, out of 150) to ~1% (half the requests × 2.8 µs); the rest is the next target (the Postgres driver, JSON, the runtime).

---

## Step 5: The quick wins: a faster allocator and two TCP options

### 5a. mimalloc: a desk shelf instead of a central stockroom

Every `Vec`, `String` and `Box` asks the **allocator** for memory and gives it back when dropped. A request
here still makes a few dozen small allocations: the parsed request, the auth header, the handler's boxed
state, one `String` per database column, the JSON, the response buffer. tokio moves tasks between threads,
so memory is often allocated on one thread and freed on another. The system allocator handles that with
shared, locked structures, and it rarely returns freed memory to the OS.

mimalloc gives each thread its own pages of same-sized blocks. Freeing on the same thread is "put it back on
my list". Freeing from another thread drops the block in that page's own return tray, with no global lock.

> **Analogy (warehouse):** workers need small boxes all day. The default allocator is **one central
> stockroom with a clerk**: queue to take a box, queue to return it, and the clerk never sends spare boxes
> back to the supplier. mimalloc gives **every worker a shelf of boxes at their desk**. Taking or returning
> one is instant, and a box borrowed from a colleague goes into that colleague's drop tray.

**The change:** two lines (`#[global_allocator] static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;`) behind a
Cargo feature that's on by default, so `--no-default-features` builds the same server with the system allocator
for comparison.

**Measured (*local*, same code, two binaries):**

| | System allocator | mimalloc |
|---|---:|---:|
| Server CPU per request (64 users, 3 runs) | 111 / 112 / 117 µs | **108 / 108 / 114 µs (−3%)** |
| Memory per connection after requests (5,000 conns) | 1.2 KB | 1.5 KB |
| RSS after all connections closed | 13.8 MB | 16.6 MB |

**An honest result for the article:** a small win on CPU, which is what limits the 4-core score, and a small
loss on memory, which at ~1.5 GB per million connections is nowhere near the 32 GB limit. Kept, but this
was measured against **macOS's** allocator. The benchmark runs on Linux with **glibc**, whose behaviour with
cross-thread frees is different, so this is one of the numbers to redo on Linux.

> Side note: per-connection memory is now 1.2 KB (system allocator) instead of the 1.4 KB measured in
> Step 2. The gzip rework removed a per-response compressor and buffer.

### 5b. `TCP_DEFER_ACCEPT`: only call the waiter once the guest has decided

Normally the kernel hands over a new connection as soon as the TCP handshake completes, before the client
has said anything. The server wakes up, finds nothing to read, goes back to waiting, and wakes up again when
the request arrives. With `TCP_DEFER_ACCEPT`, the kernel holds the connection until its **first request bytes
are there**, so the first read always finds work.

> **Analogy (restaurant):** today the host calls a waiter **the moment a guest sits down**. The waiter walks
> over, hears "I haven't looked at the menu yet", leaves, and comes back later. With deferred accept the
> host **calls the waiter only once the guest has decided**, so every trip takes an order.

It saves one wakeup and one empty read **per connection**, so it mostly makes the ramp (up to 3,300 new
connections per second, a million in total) cheaper. The timeout is 5 s (`TCP_DEFER_ACCEPT=<seconds>`): the
load generator and browsers send their request immediately.

### 5c. `TCP_QUICKACK` off: the food says "got it"

TCP confirms received data with ACKs. When a request arrives, Linux often sends an ACK right away as a tiny
packet of its own, and a few microseconds later the response goes out, which could have carried that ACK.
With quick ACKs off, the kernel waits a moment and the ACK **rides inside the response packet**: one packet
instead of two, per request. On 4 cores the kernel's network work shares the server's cores, so fewer
packets is CPU the server gets back.

> **Analogy (restaurant):** a guest orders; the waiter says **"got it!"**, walks away, and comes back with
> the food. With quick ACK off the waiter **just brings the food**, and the food is the "got it". One trip
> instead of two.

Linux can switch back into quick-ACK mode on its own, so there are two variants to compare on Linux:
`TCP_QUICKACK=accept` (turn it off once per connection, the default) and `TCP_QUICKACK=read` (turn it off again
after every read: one tiny system call per request).

**Measured:** both options are **Linux-only** and do nothing on macOS. On the Mac I could check that the server
builds and still passes everything (42/42 tests and the HTTP edge cases), but not the effect. That needs a
Linux box: count packets per request (`nstat`: `TcpOutSegs`, `TcpExtDelayedACKs`) and compare CPU with each
option on and off. A unit test (Linux only) checks that the kernel accepts both options.

### 5d. Two things deliberately not done

- **TCP keep-alive probes:** with probes on, the kernel pings every idle connection every so often, which
  means millions of pointless packets. It was part of why the Go example scored 248k (Go turns them on by default).
  Here they're **already off**: nothing sets `SO_KEEPALIVE`.
  > A hotel that phones every sleeping guest every 15 minutes to ask "are you still there?". This hotel
  > never started.
- **`panic = "abort"`:** often recommended as a free speed-up. But today a panic only kills one connection's
  task while the server keeps running. With abort, any panic kills the **whole server**, and in this
  challenge a crashed server isn't restarted. A tiny gain against losing a whole run: not worth it.

**Lesson for the article:** "quick wins" are rarely uniform wins. One brought a small CPU gain at a small
memory cost, two can only be judged on the real OS, and one popular tip was a trap for this workload.

---

## Step 6: Our own Postgres client (replacing sqlx)

**What sqlx did on every request:** borrow a connection from a pool shared by all threads (a lock and a
queue), look the SQL text up in that connection's prepared-statement cache, send `Bind`/`Execute`/`Sync`,
wait for the reply, decode every row into a generic row object and then into a struct, with a heap `String`
for each text column, format the timestamp with chrono, serialize with serde, and give the connection back.
One query, one round trip, every time.

> **Analogy (translation agency):** sqlx is a **full-service translation agency**. You hand over a letter;
> they find a free translator, check whether they've done this kind of letter before, translate it, courier
> it to the Postgres office, wait, translate the reply back, and type it up on your letterhead (Rust structs).
> Great service for anyone, but you pay for every step on every letter.

**What replaced it** ([`src/pg.rs`](src/pg.rs), ~500 lines with tests): a client that only knows this API's five
queries.

1. **Log in once per connection:** startup message, then **SCRAM-SHA-256** (the benchmark box's login method:
   salted password, HMAC proofs, and checking the server's signature too), then `Parse` the five statements
   by name. The SQL text is exactly what sqlx ran (the rules allow preparing).
2. **One small task per connection.** A request sends it "statement `post`, value 42" over a channel. The task
   takes **everything queued** (up to 64), writes all their `Bind`/`Execute`/`Sync` messages in **one write**,
   then reads the replies in order and hands each back as its `ReadyForQuery` arrives. Each query keeps its
   own `Sync`, so an error in one (a like on a missing post fails with SQLSTATE 23503) can't touch the others,
   and every write is committed before it's answered.
3. **Binary in, binary out:** ids travel as 8 raw bytes, timestamps as microseconds since 2000-01-01, text
   as its UTF-8 bytes. Nothing is printed as text and parsed back.
4. **JSON straight from the row bytes** ([`src/json.rs`](src/json.rs)): the `body` and `username` bytes Postgres
   sent are copied into the response (escaped where needed) with no `String` in between. The timestamp is
   formatted with integer math, truncated to milliseconds.
5. **Losing a connection:** the queries in flight on it fail (500), the task reconnects, and later queries work.

> **Analogy, continued:** instead of the agency, you **learn the one phrasebook page you need**. You and the
> Postgres office agree in advance on **numbered forms**: "Form 2, value 42" means "give me post 42". You write
> those 30 bytes yourself, and the courier takes **every form that's ready in one trip**, not one per trip.
> The replies come back in the same order, and you copy the answers straight onto the customer's receipt.

**Correctness checks:**
- The 42 challenge tests pass on both drivers (the "golden" checks compare feed and post JSON **byte for byte**),
  and again logged in as a SCRAM-SHA-256 user.
- A wrong password fails with a clear error, and a percent-encoded password with `@ : / %` works.
- Unit tests: the SCRAM proof matches the RFC 7677 test vector; timestamps match chrono on 20,000 random
  values; string escaping matches serde_json; message encoding is checked byte for byte.
- Postgres killing all connections mid-run: exactly one failed request per connection, then automatic recovery.

**Measured (*local* A/B, 64 users, no think time, 30 s, 2 runs each):**

| | Server CPU / request | Postgres CPU / request | Req/s |
|---|---:|---:|---:|
| sqlx (96 connections) | ~113 µs | ~219 µs | ~25,700 |
| own client, 48 connections | ~46 µs | ~187 µs | ~35,400 |
| own client, 24 connections | ~43 µs | ~176 µs | ~37,400 |
| **own client, 16 connections (default)** | **~39 µs (−65%)** | **~170 µs** | **~38,900 (+51%)** |
| own client, 8 connections | ~36 µs | ~152 µs | ~41,500 |
| own client, 4 connections | ~38 µs | ~107 µs | ~34,600 |

At 256 users: sqlx 24,500 req/s against **40,700** for our client (+66%), server CPU 110 → 30 µs per request.
Memory per connection: 1.5 → 1.2 KB. Standard 10k-user test: `p95=5.8ms p99=8.1ms err=0%`.

**Why fewer connections were faster:** with fewer connections, more queries share each write and each
round trip, so both sides spend less per query. That's batching starting to happen on its own. But each
connection is one Postgres process, and one process uses at most one core of the database box. With 4
connections Postgres used the least CPU per query but couldn't keep up. The default is **16**, about one per
core of the benchmark's 16-core database box, chosen from the database side, not from the app's core count
(on the 4-core run, "2 × cores" would have left Postgres only 8 processes).

**Where the server's CPU went:** in Step 4, 116 µs per request. Now 39 µs. The Postgres driver and its
allocations had been the biggest single cost: about two-thirds of everything the server did.

**Lessons for the article:**
1. A database driver is a translation layer, and for five fixed queries you can skip the translation.
2. Most of the gain wasn't one clever trick but removing many small costs per request (a pool lock, a cache
   lookup, a `String` per column, a timestamp formatter, a serde pass) and sharing one round trip among
   many requests.
3. Bigger isn't better for connection pools: 16 connections beat 96.

---

## Step 7: Many reads, one "Sync" (batched reads)

**What a `Sync` is:** in the Postgres protocol, `Sync` means "that's the end of this unit of work, finish it and
tell me you're ready". At every `Sync`, Postgres ends the implicit transaction, **flushes its output** (a `send()`
system call) and replies `ReadyForQuery`. And after an error, it skips everything **until the next `Sync`**:
that's how the protocol recovers.

**Before:** Step 6 already sent many queries in one write, but each with its own `Sync`. For 30 reads in a
round trip, Postgres did 30 transaction ends, 30 flushes and 30 `ReadyForQuery`s.

**After:** all the reads of a round trip go as `Bind`/`Execute` pairs followed by **one** `Sync`. Postgres runs them
back to back, flushes in big chunks and sends one `ReadyForQuery`; each query's reply ends at its
`CommandComplete`.

> **Analogy (restaurant):** every ticket used to end with "**…and confirm this order**", so for a table of 30 the
> kitchen cooked one dish, sent a runner out with it and a confirmation, cooked the next, sent another runner…
> 30 trips. Now the ticket says "**30 dishes, confirm when they're all done**": cooked back to back, sent out on a
> few big trays, one confirmation.

**The catch, and how it's handled:** one failed query makes Postgres throw away the rest of the group.

> If the kitchen finds one dish on a shared ticket can't be made, it **throws away the rest of that ticket**.
> So you only share tickets for dishes that can't fail, and you re-order anything thrown away.

- **Only reads share a `Sync`.** They practically never fail (a missing post is zero rows, not an error), and
  reading twice is harmless, so if one ever fails the skipped ones are simply **queued again**.
- **Writes keep their own `Sync`.** A like on a missing post *does* fail (the expected 404), and must not take
  other users' requests down with it. (Writes get their own trick next: group commit.)
- **Still correct:** under Postgres's default READ COMMITTED isolation each statement takes a fresh snapshot,
  even inside one transaction, so every read still sees the latest committed data.

**Checks:** 42/42 tests in both modes, the HTTP edge cases, and reconnecting after Postgres kills the
connections. A new integration test sends `post 1, divide-by-zero, post 2, post 3` under one `Sync` against a real
Postgres: post 1 succeeds, the division gets its own error (22012), and posts 2 and 3 come back for a retry and
then succeed.

**Measured (*local*):**

| Users | Connections | Mode | Queries per round trip | Queries per `Sync` | Req/s |
|---:|---:|---|---:|---:|---:|
| 64 | 16 | a `Sync` per read | 1.5 | 1.0 | 41,263 |
| 64 | 16 | **one `Sync` for the reads** | 1.4 | 1.4 | 41,910 |
| 256 | 16 | one `Sync` for the reads | 3.7 | 2.9 | 49,310 |
| 256 | 4 | a `Sync` per read | 46.4 | 1.0 | 38,384 |
| 256 | 4 | **one `Sync` for the reads** | 46.1 | 10.0 | **41,993 (+9%)** |

In the A/B harness (16 connections, 2–3 runs): +1% req/s at 64 users; at 256 users +2.5% req/s and Postgres CPU
159 → 152 µs per request.

**The most interesting result for the article: batching needs a queue.** On loopback a round trip takes ~25 µs,
so with 16 connections there's rarely more than one or two queries waiting, and there's nothing to batch. When
the queue is real (4 connections: 46 queries per round trip), one `Sync` brings +9%. The writes in the
round trip still carry a `Sync` each, which is why it's 10 queries per `Sync`, not 46. That's exactly what group
commit (next) addresses.

On the benchmark, Postgres is on another machine (longer round trips) and the load is far higher, so batches
form on their own more than on a laptop. If they're still small, the next lever is the top entries' approach:
**collect for a moment on purpose** (their "2 ms pass") or use fewer connections. That trades a little latency
for much bigger batches, and it's in the TODO to measure on Linux.

**Lesson for the article:** a batching optimization only pays when there's something to batch. Measure the
batch sizes, not just the end result: here, 1.4 queries per round trip explained a "disappointing" +1%.

---

## Step 8: Group commit (many writes, one commit)

**The cost it targets:** with `synchronous_commit=on` (the benchmark box's setting), every commit makes Postgres
**wait until its write-ahead log is flushed to disk** before saying "done". The rules require that wait:
*"writes are committed before you respond"*. They explicitly allow *group commit* as long as each response
waits for its commit.

**The trick, using the same protocol fact as Step 7:** every `Execute` before one `Sync` runs in **one implicit
transaction**, committed once at the `Sync`. So the writes of a round trip go out as `Bind`/`Execute` pairs with one
`Sync`: one transaction, **one commit, one disk flush** for the whole group, and no `BEGIN`/`COMMIT` needed. No
reply goes back until the group's `ReadyForQuery` says the commit went through.

> **Analogy (bus vs taxis):** a commit is a **trip to the bank vault** to lock the money away. Before, every
> deposit took its own taxi to the vault. With group commit, a **bus** leaves with every deposit waiting at
> that moment: one trip, many passengers. And nobody is told "your money is safe" until the bus has reached
> the vault and the door is locked.

**The catch: one bad passenger sends the whole bus back.** If one write in the group fails (a like on a post
that doesn't exist fails with 23503, the API's 404), Postgres rolls back the whole transaction.

> If one passenger's papers are wrong, the bus turns around and **nobody's money gets deposited**. So the bus
> drops that one passenger off with the bad news and goes again with everyone else.

- The write that failed gets its error (the correct 404).
- Every other write in the group was **not committed**, so it's simply sent again in the next group.
- Deadlock or serialization errors (SQLSTATE class 40) aren't anyone's fault: the whole group goes again,
  at most 5 times.

**Checks:** 42/42 tests with group commit, with a commit per write, and with dedicated write connections.
A new integration test sends a like, a like on a missing post, a new post and another like as one group:
only the bad like gets an error (23503), **the new post is not visible** (nothing from the group was committed),
and after the retry all three are committed. Killing all connections: one failed request per connection,
then automatic recovery.

**Measured (*local*, 256 users, no think time):**

| | Writes per commit | Req/s | p99 |
|---|---:|---:|---:|
| A commit per write, shared connections (3 runs) | 1.0 | 44,602 / 45,021 / 43,717 | 25–28 ms |
| **Group commit, shared connections (3 runs, default)** | 1.2 | 44,937 / 43,750 / 45,381 | 25–28 ms |
| Group commit, 1 dedicated write connection | 1.4 | 38,270 | 65 ms |
| Group commit, 1 write connection, 1,024 users | 1.9 | 44,082 | 104 ms |

**An honest null result:** on the laptop, group commit makes **no measurable difference**. Three reasons, all
useful for the article:
1. **There's little to group.** Writes are ~8% of requests (likes 15% and posts 2% of a user's actions), so a
   round trip rarely carries more than one: 1.2 writes per commit.
2. **Laptop commits are cheap.** The flush that group commit saves costs little on a local SSD. On the benchmark's
   cloud disk each flush costs much more, which is where sharing it pays.
3. **Postgres already does some of this itself.** When several connections commit at the same moment, one log
   flush covers all of them. So a share of the benefit was already there.

**Dedicated write connections** (the top entries' "group-commit writes on separate connections") were
**worse** here: p99 rose from ~25 ms to 54–65 ms. Extra Postgres processes competed for the laptop's 12 cores,
and on a write-only connection each group waits behind the previous group's flush. They're implemented
(`DB_WRITE_CONNS`) but off by default, to re-check on Linux where Postgres has its own 16 cores.

**Lesson for the article:** some optimizations target a cost your test machine doesn't have. Group commit
saves disk flushes; a laptop SSD makes flushes cheap and the load test has few writes. It stays on because it's
correct, costs nothing measurable, and the real disk is where it counts, but I'm not claiming a gain I
didn't measure.

---

## Step 9: Pipelining across batches (built, measured, and left off by default)

**The idea:** each Postgres connection used to send a batch, then **wait for every reply** before sending the
next one. With the database on another machine, a round trip is mostly time on the wire, and the connection sits
idle for all of it. Pipelining splits each connection in two: a **sender** keeps sending new batches while a
**receiver** reads the replies of earlier ones, in order. `DB_PIPELINE=N` allows up to N batches in flight; 1 is
the old behaviour.

> **Restaurant:** the waiter used to walk an order to the kitchen and **stand at the hatch until every dish was
> ready**, while new orders piled up in the dining room. With pipelining, the waiter drops off the order and goes
> straight back for the next one; a runner brings the dishes out as they're done.

**Keeping it correct:** every batch keeps its own `Sync`s, so a failed read or a rolled-back write group in one
batch can't affect the next. Retries go back to the sender and go first in a later batch. If the connection breaks,
everything in flight fails (one 500 per connection), and the task reconnects. Checks: 42/42 tests with depth 1 and
4; the existing integration tests; and a new one where **600 concurrent queries share one connection** (reads,
likes on missing posts, new posts) with up to 8 batches in flight. Every caller got its own correct answer, every
new post was committed exactly once, and the batches really did overlap.

**A bug it found (in group commit, not pipelining):** in that test, a group with several likes on missing posts
needs several rounds, one bad write removed per round, and the *innocent* writes were being charged an attempt
each time. After 5 rounds they gave up with an error. Fixed: a rollback caused by another write's error no longer
uses up an attempt (each round removes at least one bad write, so it always finishes). Only deadlock-type errors
(SQLSTATE class 40) count toward the limit.

**Measured** (Docker: server on 4 CPUs, Postgres on 3, network delay added to every server ↔ Postgres round trip
with `tc netem`, 16 connections):

*Busy: 256 users with no think time, Postgres at 100 % of its CPUs:*

| delay | depth | req/s | p95 | p99 | queries per round trip | Postgres µs per request |
|---|---:|---:|---:|---:|---:|---:|
| 0 | **1** | **32,673** | **15.6 ms** | **21.5 ms** | 10.7 | 93 |
| 0 | 4 | 31,121 | 19.3 ms | 26.5 ms | 3.0 | 95 |
| 0 | 16 | 30,356 | 21.1 ms | 28.7 ms | 1.3 | 98 |
| 0.25 ms | **1** | **33,492** | **14.4 ms** | **19.3 ms** | 10.4 | 88 |
| 0.25 ms | 4 | 32,795 | 17.3 ms | 23.5 ms | 3.0 | 88 |
| 0.25 ms | 16 | 30,778 | 20.2 ms | 27.3 ms | 1.3 | 96 |
| 1 ms | 1 | 32,755 | **13.6 ms** | **17.1 ms** | 11.2 | 85 |
| 1 ms | 4 | **33,302** | 14.9 ms | 19.8 ms | 3.1 | 89 |
| 1 ms | 16 | 31,265 | 18.9 ms | 25.5 ms | 1.3 | 95 |

*Realistic: 30,000 users with normal think time (~1,340 req/s), Postgres mostly idle:*

| delay | depth | p50 | p95 | p99 |
|---|---:|---:|---:|---:|
| 1 ms | 1 | 2.14 ms | 3.58 ms | 6.45 ms |
| 1 ms | 4 | 2.16 ms | 3.48 ms | **5.28 ms (−18 %)** |

**What it shows: waiting at the hatch was also what made the tickets big.** While a connection waits for replies,
new requests queue up, so the next batch carries ~11 queries; with pipelining it goes out almost at once with
~1.3. Big batches are cheaper for Postgres (fewer `Sync`s, flushes and wakeups per query). So when Postgres is the
bottleneck, which is exactly the case at high load, **the old behaviour wins**: the best throughput and p99 at every
delay except one (+2 % req/s at 1 ms with depth 4, at the cost of a 16 % worse p99). Pipelining only helped the
tail at light load (p99 6.4 → 5.3 ms), where latency was already far under the limits.

> **Restaurant, continued:** the kitchen cooks most efficiently from **big tickets**. A waiter who never waits
> brings one dish's worth of order at a time; the kitchen spends more time reading tickets than cooking, and at
> rush hour that's what limits the restaurant.

**Decision:** the default stays **depth 1** (`DB_PIPELINE=1`); deeper pipelines stay available. The case for them
is a database with spare capacity and a slow network, which only a real multi-machine setup can show. A
smarter version would pipeline only when the queue is short (light load) and wait when it's long, the same
trade-off as a deliberate batching window.

**Lesson for the article:** an optimization can remove one cost (idle time on the wire) and quietly remove a
benefit that came with it (natural batching). Measure under the load where it matters. Here, "send sooner" lost
to "send bigger" whenever the database was busy.

---

## Load test: 100,000 users in Docker on the Mac

**Result: 100,000 concurrent users, p95 0.94 ms, p99 3.96 ms, 0 errors in 1.2 million requests**, measured with
the challenge's own scoring tool over 5 minutes. The server used about a third of one core (of the 4 it was
given) and 485 MB. Full write-up: [loadtest/REPORT.md](loadtest/REPORT.md).

**Setup.** Docker Desktop's Linux VM: the server on CPUs 0–3 (a linux/arm64 build cross-compiled on the Mac with
`cargo zigbuild`, because Docker couldn't download Rust through its proxy), Postgres 16 on CPUs 4–6, and `mload` on
CPUs 7–9. Fresh copy of `feed_seed`, 60 s ramp + 4 min hold.

**The story for the article: twice, the test measured the guests, not the restaurant.**
The first two runs **failed** (p95 ~12 s, p99 13–18 s) with one `mload` container, and both stalled at exactly
**~65,000 connections**, even when the second run opened them half as fast. During the stall the load generator
burned all 3 of its CPUs while the server idled at 8–22 % CPU.

> *Analogy:* a restaurant with a hundred thousand guests, all arriving through **one front door** that has about
> 65,000 numbered coat hooks. Once most hooks are taken, the cloakroom attendant spends ages walking along the
> rack to find a free one. Guests pile up at the door, the kitchen stands idle, and then the whole queue arrives
> at the tables at once, all of them annoyed about the wait. Nothing was wrong with the kitchen. **Opening three
> doors, each with its own coat rack,** fixed it: 33,000 guests per door, no queue.

Technically: one client IP has ~64,500 ports (range 1024–65535). Linux can reuse a port for the other server port,
but once most are taken, `connect()` spends its time hunting for a free one. **Three `mload` containers** (own IP
each, ~33k connections each, started together with `-start`, merged with `mload -merge`) passed with a large
margin. Every generator stayed under 50 % CPU, so this time the client wasn't the limit.

| run | generators | ramp | req/s | p95 | p99 | errors | verdict |
|---|---:|---:|---:|---:|---:|---:|---|
| 1 | 1 | 60 s | 3,424 | 12,159 ms | 18,103 ms | 0 | fail (generator stalled at 65k connections) |
| 2 | 1 | 120 s | 3,066 | 12,280 ms | 13,166 ms | 0 | fail (same stall, so a count limit, not speed) |
| **3** | **3** | 60 s | **3,984** | **0.94 ms** | **3.96 ms** | **0** | **pass** |

**Numbers worth quoting:**
- ~4,000 req/s on 0.31 cores on average: **~78 µs of CPU per request**, including the kernel's networking inside
  the VM.
- **~4.9 KB per open connection** in total (485 MB / 100k). That includes the kernel's socket buffers, which Docker
  counts against the container. The process itself was ~1.2 KB per connection on macOS (Step 6), so the kernel is
  now the bigger part: that's TODO §8.

**Then 250,000 on the same 4 cores: inconclusive, the measuring tool ran out of CPU.** p95 6.8 s, p99 13.2 s,
0 errors. The server used only 1–1.5 of its 4 cores, while the 8 load generators were at 265–287 % of their 3
CPUs. A number for the article: **the load generator spends ~4× more CPU per request than the server** (~315 µs
vs ~78 µs). One laptop can't both run the restaurant and play a quarter of a million guests. Details in
[loadtest/REPORT.md](loadtest/REPORT.md).

**Then 150,000 users on a 2-core server: pass.** p95 2.2 ms, p99 18.3 ms, 0 errors in 1.8 million requests.
Halving the server's cores freed CPU for 5 load generators, which stayed at ~17 % (a clean measurement). That's
75,000 users per core, **the per-core load of 1.2 million users on 16 cores**, and the server still used only a
quarter of its 2 cores (~80 µs per request, 4.8 KB per connection). In restaurant terms: we shrank the kitchen
to two cooks so the dining room had space for more guests, and the two cooks were still mostly waiting for
orders.

**Then 250,000 on the same 2 cores: fail, and the laptop itself was the limit.** p95 1.4 s, p99 2.6 s, still 0
errors. Server (peak 74 % of 2 cores), Postgres (peak 90 %) and 10 load generators (peak 92 %) together filled
most of the VM's 10 CPUs, and latency came in waves of a few seconds. In restaurant terms: the kitchen, the
pantry and the guests all share one small building, and at a quarter of a million guests there's no room to
move. It doesn't tell us which one gives out first in a real building. So on one laptop, **150k on 2 cores is
the honest best result**; the next real number needs separate machines.

**And 200,000 on 2 cores: pass.** p95 31 ms, p99 342 ms, 0 errors in 2.26 million requests. That's **100,000
users per core, the per-core load of 1.6 million users on 16 cores**, with the server peaking at 59 % of its two
cores. It's the highest level that passes on this laptop. Across every Docker run, not one request failed.

**Caveats:** one VM on one laptop (not separate machines), arm64 rather than the benchmark's Xeon, a warm
database that fits in memory, and one run instead of three. 100k isn't the limit: going higher needs more memory
than the VM's 7.65 GB and more client IPs.

---

## Measurement method (for the article's credibility section)

- **Correctness:** the challenge's 42-check suite (`test/run.sh`) after every change, plus our own HTTP
  edge-case script (pipelining, split packets, `Connection: close`, gzip).
- **Memory:** a probe opens 5,000 keep-alive connections and records server RSS (`ps -o rss`) at each stage:
  accepted, after `/posts/:id`, after `/feed`, after an authenticated like.
- **Load:** the challenge's own load generator `mload` with the scoring settings
  (`-gzip -think-scale 2.5`): 10,000 users, 30 s ramp, 2 min hold. A laptop runs out of client ports long
  before the server breaks, so the real limit needs Linux machines.

## Scoreboard so far

| Step | Memory / connection | Local 10k-user p95 | Notes |
|---|---:|---:|---|
| 0. Baseline axum + SQLx | 27.4 KB | 5.1 ms | official: 413k users (16 cores), 114k (4 cores) |
| 1. SO_REUSEPORT | 27.4 KB | 5.6 ms | no local change, as expected |
| 2. Own HTTP/1.1 | **1.4 KB** | 5.2 ms | 20× less memory per connection |
| 3. `test_before_acquire` off | 1.4 KB | 5.6 ms | +26% req/s at 64 users, −22% server CPU per request |
| 4. Own gzip (trained codes, ≥ 1 KB only) | 1.4 KB | 5.1 ms | feed gzip 28 → 2.8 µs, −23% server CPU per request |
| 5. mimalloc, `TCP_DEFER_ACCEPT`, `TCP_QUICKACK` off | 1.5 KB (1.2 KB with system allocator) | – | −3% server CPU per request (mimalloc); TCP options to measure on Linux |
| 6. Own Postgres client + JSON from row bytes | 1.2 KB | 5.8 ms | server CPU per request ~113 → ~39 µs (−65%), +51% req/s at 64 users |
| 7. Reads under one `Sync` | 1.2 KB | – | +1–2.5% req/s with small local batches; +9% when batches are big (46 per round trip) |
| 8. Group commit for writes | 1.2 KB | 4.5 ms | neutral locally (1.2 writes per commit); dedicated write connections worse, so off |
| 9. Pipelining across batches | 1.2 KB | – | off by default: busy Postgres does better with big batches (depth 1: 32.7k req/s, p99 21 ms vs depth 16: 30.4k, 29 ms); +18 % better p99 at light load with 1 ms delay. Fixed a group-commit retry bug |
| **Load test (Docker, 200k users, 2 cores)** | ~4.7 KB incl. kernel | **31 ms** (p99 342 ms) | 0 errors, peak 59 % of 2 cores; per-core load of 1.6M on 16 |
| **Load test (Docker, 150k users, 2 cores)** | ~4.8 KB incl. kernel | **2.2 ms** (p99 18.3 ms) | 0 errors, 0.48 of 2 cores; per-core load of 1.2M on 16 |
| **Load test (Docker, 100k users)** | ~4.9 KB incl. kernel | **0.94 ms** (p99 3.96 ms) | 0 errors, ~1/3 of a core, 485 MB; needed 3 load generators |
