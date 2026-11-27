# Load test plan

## Target
- **System:** the feed API in this folder (originally `submissions/rust-axum-shaikhn1750` in the challenge repo), started with `start.sh`.
- **Environment, stage 1 (now):** the developer's Mac (12 cores, 24 GB). The server listens on two ports
  (`PORT=3900`, `EXTRA_PORT=3901`, users split evenly, as in the challenge), with Postgres 17 on the same machine
  (a throwaway cluster on port 5433, a fresh copy of `feed_seed` for every run).
- **Environment, stage 2 (later, only after a go-ahead and a cost estimate):** Linux VMs like the challenge's:
  a 16-vCPU app box, a separate 16-vCPU Postgres 18 box, and load-generator VMs in the same region.

## Ownership
The developer wrote and runs this server and its database; both are local test instances. No third-party
services are called by the API (no payments, email, or external APIs), so the load reaches nothing else.

## Criteria
The challenge's pass rule, which is also the skill's default, measured end to end by the load generator over
the whole step or hold:
- **p95 < 500 ms**
- **p99 < 1,000 ms**
- **errors < 1 %** (status ≥ 400 or no response)

## The question
**Can the server hold a set number of concurrent users?** Holds at that number and at 1.5×, each 3 times,
median. The number will be chosen at phase 5:
- **On the Mac:** limited by the load generator, not the server. macOS gives a client ~16k source ports per
  target IP and port, so two ports give ~32k connections at most, and k6, Postgres and the server share 12
  cores. Expect a test of up to ~20–25k users.
- **On Linux VMs:** up to the challenge's targets (1,000,000 users on 16 cores; the 4-core score is the ranked one).

## Tool
k6, with the skill's templates (`hold.js`, `staircase.js`, `lib.js`) and a `journey.js` that mirrors the
challenge's own load generator (`bench/mload`) user exactly, checked against it in calibration (phase 3).
`mload` stays available as the official cross-check.

## Platform notes
- Self-hosted, no CDN, no firewall or rate limiter in front: nothing to allow-list locally.
- On the Mac, Postgres shares the CPU with the server and the load generator. The number is a lower bound for
  the server alone, and it says nothing about the benchmark box.

## Cost
- Stage 1: free.
- Stage 2: estimated at phase 4, before anything is created (a few dollars an hour for app + DB + generators).
