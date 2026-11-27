# User profile

## Source
There are no production logs: this API exists for the Million Users Challenge, and the challenge defines its
user exactly, in its scoring tool [`bench/mload/main.go`](https://github.com/arjaythedev/million-users-challenge/blob/main/bench/mload/main.go), run with
`-think-scale 2.5 -gzip`. This profile is that definition, worked out into numbers (`profile.json`).

## One user, step by step (think times already × 2.5)
1. Open the feed: `GET /feed` (20 newest posts).
2. Read for **7.5–17.5 s** (uniform).
3. Open one post picked at random from that feed: `GET /posts/:id`.
4. Read for **7.5–20 s**.
5. Like it with probability **15 %**: `POST /posts/:id/like` (signed in).
6. Write a post with probability **2 %**: `POST /posts` with `{"body":"<username> says hi at <time> (VU n, iter i)"}`.
7. Idle for **12.5–37.5 s**, then start again.

Before the first request, every user waits 0–5 s (not scaled), so users don't move in lockstep. If the feed
fails, the user waits 7.5–17.5 s and tries the feed again. Every request sends `Accept-Encoding: gzip`. Each user
keeps one keep-alive connection, to one of the two ports.

## Numbers
- One iteration: **51.25 s** on average ((5 + 5.5 + 10) × 2.5), with **2.17 requests**.
- **r = 0.0423 req/s per user**, so 1,000,000 users ≈ 42,300 req/s.
- Mix: `GET /feed` 46.1 %, `GET /posts/:id` 46.1 %, `POST /posts/:id/like` 6.9 %, `POST /posts` 0.9 %.
- **92.2 % reads / 7.8 % writes.**

## Accounts and writes
- **Accounts:** the 20,000 test users the seed creates, with pre-signed tokens in `seed/tokens.json` (valid for
  ~10 years). User *n* uses token *n* mod 20,000, as `mload` does. Never a real person's account.
- **Writes are real rows** in the local test database: likes and posts. Every run starts from a fresh copy of
  `feed_seed`, so nothing needs cleaning up. The API calls no third-party services, so writes have no side effects.

## Summary
> One active user makes about **0.042 req/s** (one visit every ~51 s, 2.17 requests per visit). **92 % reads / 8 %
> writes.** Every visit: feed → read → open a post from it → read → like it 15 % of the time, write a post 2 % of
> the time → idle. At 1,000,000 users that's ~42,300 req/s, the challenge's own figure.

## Calibration

Per-user rate: profile **0.0423 req/s**, k6 **0.0461 req/s** (+8.8%) within ±15%.

Endpoint shares, renormalized over the 4 profiled endpoints the journey calls (100.0% of real traffic):

| endpoint | profile | k6 | diff (pts) | |
|---|---:|---:|---:|---|
| `GET /feed` | 46.1% | 45.9% | -0.1 | ok |
| `GET /posts/:id` | 46.1% | 45.4% | -0.7 | ok |
| `POST /posts/:id/like` | 6.9% | 7.1% | +0.2 | ok |
| `POST /posts` | 0.9% | 1.0% | +0.1 | ok |

The k6 rate is above the profile's 0.0423 because a short run counts every user's front-loaded first request
(after a 0–5 s offset, not a full 51 s cycle). The challenge's own tool shows the same effect over the same window:

**Cross-check against `mload`** (30 users, 60 s ramp + 4 min hold, same server, fresh database):

| | per-user req/s | `GET /feed` | `GET /posts/:id` | `POST /posts/:id/like` | `POST /posts` |
|---|---:|---:|---:|---:|---:|
| `mload` (challenge scoring tool) | 0.0451 | 47.7 % | 44.1 % | 6.8 % | 1.4 % |
| k6 `journey.js` | 0.0461 (+2 %) | 45.9 % | 45.4 % | 7.1 % | 1.0 % |

**Calibrated:** the k6 user matches `mload`'s within 2 % on rate and within 2 points on every endpoint.

## Load-generator sizing (Mac)
k6 used ~780 MB and 7 % CPU for 2,000 users: **~0.4 MB per user**, so memory allows ~30,000+ users on this Mac.
The local ceiling is **ports**: macOS gives a client ~16,384 source ports per server port, so the two ports allow
~32,000 connections in total.
