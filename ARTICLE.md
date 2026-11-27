# How I Made a Rust Server Hold 200,000 Users on 2 CPU Cores

*Nine optimizations, explained with a restaurant, and the numbers before and after each one.*

---

I started with a perfectly normal Rust web server. It was built the way most tutorials would tell you: the
popular **axum** framework, the **SQLx** database library, Postgres behind it, and gzip compression turned on.
It worked well and was already fast.

Then I asked a different question: **how many people can this one server look after at the same time?**

Not "how many requests per second can it blast through", but how many *real users*, each with the app open,
scrolling, reading, occasionally liking something. By the end, the same small API held **200,000 simultaneous
users on just 2 CPU cores**, without a single failed request.

This article walks through every change in plain language. Each one comes with a restaurant analogy, because
a web server really is a lot like a restaurant.

---

## The app and the "user"

The API is a tiny social feed with a handful of endpoints:

- **Open the feed:** the 20 newest posts
- **Open one post**
- **Like a post** (needs a login token)
- **Write a post** (needs a login token)

A simulated user behaves like a person:
1. Open the feed and read it for a while.
2. Open one of the posts and read that.
3. Sometimes like it (15% of the time).
4. Rarely write a post (2% of the time).
5. Go idle, then start again.

On average **one user makes one request about every 24 seconds**. That sounds tiny, but every user keeps
their connection open the whole time. So 200,000 users means **200,000 open connections**, most of them idle
at any moment, plus thousands of requests per second.

I set myself some strict rules so the result would be honest:
- **No caching.** Every request really goes to the database.
- **Every login token is checked** on every request.
- **Every write is saved to disk** before the user gets an answer.
- **The SQL queries never change.** Only how they're sent and handled.

The pass mark: 95% of requests answered in under **500 ms**, 99% in under **1 second**, and fewer than **1%**
errors.

---

## The starting point: where did the memory go?

Before changing anything, I measured. I opened 5,000 connections, sent one request on each, and then let them
sit idle.

**Each idle connection kept about 27 KB of memory.** The framework gives every connection its own read buffer
(16 KB), write buffer (8 KB) and some bookkeeping, and keeps them even while the user is doing nothing.

27 KB doesn't sound like much. But multiply it by hundreds of thousands of users and **the server runs out of
memory long before it runs out of CPU.**

> **The hotel version:** every guest gets their own room-service tray, notepad and menu, which stay in their
> room for the whole stay, even while they sleep. With enough guests, the hotel runs out of space for trays,
> though almost all of them sit unused.

That one measurement shaped the whole project: **idle connections have to be cheap.**

---

## Step 1: Give every waiter their own door (`SO_REUSEPORT`)

**Before:** the server had one "listening socket" per port. Every new user came in through it, one at a time.

**After:** the server opens **one listening socket per CPU core**, all on the same port. The operating system
spreads new users across them evenly.

> **Restaurant:** the restaurant used to have **one front door**, and all the waiters crowded around it to
> seat guests. Now **each waiter has their own door**, and a host outside sends each arriving guest to the
> next free one. Nobody jostles at a single entrance.

**Result:** no visible change in my tests. That's expected: this helps when thousands of people arrive at
once, and my tests at that point didn't create that rush.

**Lesson:** not every famous optimization shows up in every test. Know which problem it solves, and test the
situation where that problem happens.

---

## Step 2: Write my own HTTP layer (the big memory win)

This was the most important change.

General-purpose web frameworks are built to handle everything: HTTP/2, streaming uploads, middleware chains.
My API needed four routes over plain HTTP/1.1. So I replaced the framework with about **280 lines of my own
HTTP code**:

- Each connection is a tiny task that **holds no buffer while it waits**.
- When a request arrives, it's read into **one 64 KB buffer shared by every connection on that CPU core**.
- A small, fast parser reads only what the route needs.
- The response is built and sent in one piece.

It still supports everything real clients do: keep-alive, several requests in one packet, a request split
across packets, and closing the connection.

> **Hotel:** instead of a tray, notepad and menu in every room, each floor has **one shared room-service cart**.
> A guest who wants something uses the cart for a minute, then it moves on. Rooms hold nothing but the guest.

| | Before | After |
|---|---:|---:|
| Memory per idle connection | 27.4 KB | **1.4 KB** |
| Server memory with 10,000 users | 284 MB | **24 MB** |
| Latency (95th percentile) | 5.1 ms | 5.2 ms |

**20× less memory per connection, with the same speed.**

**Lesson:** if you want to hold many users, **memory per idle connection** matters more than raw speed.

---

## Step 3: Stop phoning the kitchen before every order

The database library had a safety setting turned on by default: before each query it asks the database
"are you still alive?" and waits for an answer. That's a whole extra round trip on **every single request**,
doing no useful work.

I turned it off. That's one line of code. If a database connection ever does die, the one request that hits
it fails, the connection is replaced, and everything else carries on.

> **Restaurant:** before taking each order to the kitchen, the waiter **phones the kitchen to ask "are you
> still open?"**, waits for "yes", and only then walks the order over. The kitchen has been open all night.
> Just walk the order over.

| | Check on | Check off |
|---|---:|---:|
| Requests per second (64 busy users) | 19,010 | **23,990 (+26%)** |
| Server CPU per request | 204 µs | **160 µs (−22%)** |

**Lesson:** read your library's defaults. The safest general setting can double the work on your busiest path.

---

## Step 4: Make compression nearly free

Compressing responses with gzip is like **packing a parcel before shipping it**. Smaller parcels travel faster,
but packing takes the packer's time. My server was wasting packing effort in four ways.

**4a. Don't gift-wrap a postcard.** A "like" response is 52 bytes. After gzip it became **64 bytes**: the
packaging was bigger than the contents. Now only responses of 1 KB or more are compressed, which in practice
means just the feed.

**4b. Don't build a new stove for every dish.** The old code created a brand-new compressor for every response:
about 300 KB of tables set up and thrown away each time. Now each CPU core keeps one compressor and reuses it.

**4c. Pack straight into the delivery box.** The response used to be compressed into one buffer and then copied
again behind the HTTP headers. Now space for the headers is reserved up front, so the compressed data is never
copied.

**4d. Design the shorthand once.** A normal compressor invents a custom "shorthand dictionary" for every response
and ships it inside the response. But every feed looks similar. So my own small encoder (about 300 lines) builds
**one good dictionary at startup**, from made-up sample data, and reuses it for every response.

> **Restaurant (or office):** a secretary who writes a **new shorthand dictionary for every letter** and staples it
> to the letter. Every letter is a similar memo, so design one shorthand once and reuse it.

(This isn't caching. Every response is still compressed fresh from real data. Only the *method* is reused, like
reusing a language, not a sentence.)

| Compressing one feed response | Size | Time |
|---|---:|---:|
| Before: new compressor each time | 714 B | 28.1 µs |
| A well-known fast library | 752 B | 12.3 µs |
| **My own encoder** | 872 B | **2.8 µs** |

**10× faster than before**, for slightly larger output. Overall, server CPU per request dropped **23%**.

**Lesson:** a small piece of code built for *your* data can beat a famous general-purpose library.

---

## Step 5: Three quick wins (and one I skipped)

**A faster memory allocator (mimalloc).** Every request asks for small pieces of memory and gives them back.
The default allocator works like **one central stockroom with a queue**. mimalloc gives **every worker a shelf
of boxes at their own desk**. Result: about **3% less CPU** per request, for slightly more memory.

**Only call the waiter once the guest has decided (`TCP_DEFER_ACCEPT`).** Normally the server is woken up the
moment a connection opens, before the user has asked for anything. It finds nothing to do and goes back to sleep.
With this option, the operating system only wakes the server once the first request has actually arrived.

> The host used to call a waiter **the moment a guest sat down**, and the waiter heard "I haven't looked at the
> menu yet". Now the host calls the waiter **once the guest is ready to order**.

**Let the food say "got it" (`TCP_QUICKACK` off).** Networks confirm received data with small acknowledgement
packets. Normally one goes out right away, and the response follows a moment later. With this option the
acknowledgement **rides along inside the response**: one packet instead of two.

> The waiter used to say **"got it!"**, walk away, then come back with the food. Now the waiter **just brings the
> food**. The food is the "got it".

**Skipped on purpose:** a popular tip is to make the program abort entirely on any internal error, for a tiny
speed gain. But then a single bug would take down the **whole server**, instead of just one connection. Not
worth it.

**Lesson:** "quick wins" aren't always clean wins. Some cost a little elsewhere, and some need the real operating
system (Linux) to show any effect.

---

## Step 6: Speak the database's language directly

This was the biggest CPU win.

The database library did a lot on every request: borrow a connection from a shared pool, look up the query in a
cache, convert every column into a general-purpose Rust value, format the date, then turn it all into JSON.

> **Translation agency:** the library is a **full-service translation agency**. You hand over a letter, they find
> a free translator, translate it, courier it to the database, wait, translate the reply back and type it up
> nicely. Great service, but you pay for every step on every letter.

I replaced it with **my own Postgres client** (about 500 lines) that only knows this API's five queries:

- **Agree on numbered forms once.** When a connection opens, it logs in and registers the five queries by name.
  After that, "form 2, value 42" means "give me post 42".
- **One courier trip for many forms.** Requests waiting at the same moment are sent together in one write, and
  the replies come back in order.
- **Numbers stay numbers.** IDs and dates travel as raw bytes, not as text that has to be written out and read
  back.
- **Copy answers straight onto the receipt.** The JSON response is written directly from the bytes the database
  sent, with no in-between objects.

> **Phrasebook:** instead of the agency, you **learn the one phrasebook page you need**, fill in short numbered
> forms yourself, and send every ready form in one trip.

| (64 busy users) | Before | After |
|---|---:|---:|
| Server CPU per request | ~113 µs | **~39 µs (−65%)** |
| Requests per second | ~25,700 | **~38,900 (+51%)** |

A surprise: **fewer database connections were faster.** 16 connections beat 96, because with fewer connections
more requests share each trip.

**Lesson:** when your queries never change, you can skip the general-purpose translation layer. And a bigger
connection pool isn't automatically better.

---

## Step 7: One "confirm" for a whole batch of reads

In the Postgres protocol, a **Sync** message means "that's the end of this piece of work, finish it and confirm".
Every confirmation costs the database a little: it ends a transaction, flushes its output, and sends a "ready"
message.

Before, every read had its own Sync. Now **all the reads in one trip share a single Sync**.

> **Restaurant:** every ticket used to end with "**…and confirm this order**". For a table of 30, the kitchen cooked
> one dish, sent a runner, cooked the next, sent another runner… 30 trips. Now the ticket says "**30 dishes, confirm
> when they're all done**".

There's one catch: if any query in the batch fails, Postgres throws away the rest. That's fine for reads: they
almost never fail, and if one does, the others are simply sent again. Writes, which *can* legitimately fail (liking
a post that doesn't exist), stay separate.

**Result:** +1–2.5% in normal tests, but **+9% when there was a real queue** to batch. On my laptop the database
answered so fast that there was rarely much waiting to batch.

**Lesson:** batching only pays when there's something to batch. Measure your batch sizes, not just the final speed.

---

## Step 8: Group commit (a bus instead of taxis)

Saving a write safely means waiting until the database has written it to disk. That wait is the slowest part of
any write.

The trick: everything sent before one Sync runs as **one transaction**. So the writes that arrive together are
saved with **one disk flush** instead of one each. Nobody gets an answer until the shared save has finished.

> **Bus vs taxis:** each deposit used to take its own **taxi to the bank vault**. Now a **bus** leaves with every
> deposit waiting at that moment: one trip, many passengers. And nobody is told "your money is safe" until the bus
> has reached the vault and the door is locked.
>
> If one passenger's papers are wrong, the bus turns around and nobody's money is deposited. So the bus **drops
> that one passenger off with the bad news and goes again** with everyone else.

**Result: no measurable difference on my laptop**, and I want to be honest about that. Writes are only about 8% of
requests, so there was rarely more than one waiting at a time. And a laptop SSD makes disk flushes cheap. On a
cloud server with a slower disk and more traffic, this is where it pays. I kept it because it's correct and costs
nothing.

**Lesson:** some optimizations target a cost your test machine simply doesn't have. Don't claim a gain you didn't
measure.

---

## The scoreboard

| Step | Memory per connection | Server CPU per request |
|---|---:|---:|
| Starting point | 27.4 KB | ~204 µs |
| Own HTTP layer | **1.4 KB** | |
| No "are you alive?" check | | ~160 µs |
| Own gzip | | ~116 µs |
| Faster allocator | | ~108 µs |
| Own Postgres client | **1.2 KB** | **~39 µs** |

**About 20× less memory per connection and about 5× less CPU per request**, with the same SQL and no caching.

---

## The load tests: putting it to work

I ran everything inside Docker on my Mac: the server, Postgres, and the load generators, each pinned to its own
CPU cores so they didn't steal from each other. Every test lasted 5 minutes, and every request counted toward the
result.

### First, the test itself broke (twice)

My first two runs at 100,000 users **failed badly**: requests took 12 to 18 seconds. But the server was barely
working, at about 10–20% CPU. The load generator, the program pretending to be the users, was using 100% of its
CPU.

Both runs got stuck at exactly **65,000 connections**. That number is a clue: one computer address has roughly
65,000 network ports for outgoing connections. Once most are taken, finding a free one becomes very slow.

> **Restaurant:** 100,000 guests arriving through **one front door with about 65,000 coat hooks**. Once most hooks are
> taken, the cloakroom attendant spends ages hunting for a free one. Guests pile up at the door while the kitchen
> stands idle. **The fix was more doors**, each with its own coat rack.

I split the load across **three generators, each with its own address**. The next run passed easily.

**Lesson:** when a load test fails, check the load generator before you blame the server.

### The results

| Users | Server CPU cores | Requests/sec | 95% under | 99% under | Errors |
|---:|---:|---:|---:|---:|---:|
| 100,000 | 4 | 3,984 | **0.94 ms** | **3.96 ms** | 0 |
| 150,000 | 2 | 5,977 | **2.2 ms** | **18.3 ms** | 0 |
| **200,000** | **2** | **7,537** | **31 ms** | **342 ms** | **0** |
| 250,000 | 2 | 9,202 | 1,376 ms | 2,627 ms | 0 (failed on speed) |

**200,000 users on 2 cores passed**, with 2.26 million requests and not one error. At its busiest the server used
less than 60% of its two cores, and memory stayed at about **4.7 KB per connection**, including the operating
system's own share.

At 250,000 it failed, but the server wasn't clearly the problem. Postgres, the server and ten load generators were
all squeezed into one laptop and competing for the same CPUs. That's the limit of testing on one machine. The next
step is separate servers for the app, the database and the load generators.

One number surprised me: **the load generator used about 4× more CPU per request than the server it was testing.**
Pretending to be a quarter of a million people is harder work than serving them.

---

## What I'd tell anyone trying this

1. **Measure first.** The biggest problem (27 KB per idle connection) wasn't where I'd have guessed.
2. **Memory per idle connection decides how many users you can hold.** Speed decides how fast you answer them.
3. **General-purpose tools pay for flexibility you may not need.** Small code built for your exact job (HTTP,
   gzip, the database client) won every time here.
4. **Read the defaults.** One line (turning off the "are you alive?" check) saved 22% CPU.
5. **Batching needs a queue.** If nothing is waiting, there's nothing to batch.
6. **Be honest about null results.** Group commit did nothing measurable on a laptop, and that's worth saying.
7. **Check your test, not just your code.** Twice, my "server failure" was the load generator running out of road.

From a standard Rust server to **200,000 users on 2 cores**, with no caching, every write saved to disk and every
login checked. And the restaurant analogy held up the whole way: give every waiter a door, keep the tables empty
until guests order, stop phoning the kitchen, and send the bus instead of a fleet of taxis.
