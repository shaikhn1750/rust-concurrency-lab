#!/usr/bin/env bash
# Confirmation holds on the Mac (phase 5), one level at a time:
#   fresh copy of feed_seed + fresh server -> 2-minute warm-up at 10 % (discarded) -> run-holds.sh (3 x 5-minute
#   holds, 60 s cooldown, median), while a monitor records CPU/memory of k6, the server and Postgres every 10 s.
#
#   ./run-mac.sh 20000 30000
#
# Needs: the throwaway Postgres 17 on localhost:5433 with feed_seed, k6, jq; target/release/feed-api built.
set -uo pipefail
LT="$(cd "$(dirname "$0")" && pwd)"
SUB="$(cd "$LT/.." && pwd)"
ROOT="${CHALLENGE_DIR:-$SUB/../million-users-challenge}"   # checkout with seed/tokens.json
export PATH="/opt/homebrew/opt/postgresql@17/bin:$PATH" PGHOST="${PGHOST:-localhost}" PGPORT="${PGPORT:-5433}"
# What hold.js / journey.js read (k6 passes the environment to __ENV):
export BASE_URL=http://127.0.0.1:3900 BASE_URLS=http://127.0.0.1:3900,http://127.0.0.1:3901
export TOKENS_FILE="$ROOT/seed/tokens.json" RESULTS_DIR=results K6_NO_USAGE_REPORT=true
ulimit -n 90000
cd "$LT"
mkdir -p results

monitor() { # every 10 s: k6, server, Postgres CPU (% of one core) and memory (MB)
  echo "time,k6_cpu,k6_mb,server_cpu,server_mb,postgres_cpu,postgres_mb,load1"
  while sleep 10; do
    k6=$(ps -A -o %cpu=,rss=,comm= | awk '$3 ~ /(^|\/)k6$/ {c+=$1; m+=$2} END {printf "%.0f,%.0f", c, m/1024}')
    sv=$(ps -A -o %cpu=,rss=,command= | awk '/release\/feed-api/ && !/awk/ {c+=$1; m+=$2} END {printf "%.0f,%.0f", c, m/1024}')
    pg=$(ps -A -o %cpu=,rss=,comm= | awk '$3 ~ /postgres/ {c+=$1; m+=$2} END {printf "%.0f,%.0f", c, m/1024}')
    echo "$(date -u +%H:%M:%S),$k6,$sv,$pg,$(sysctl -n vm.loadavg | awk '{print $2}')"
  done
}

for N in "$@"; do
  echo "=== level $N users: fresh database + server, $(date -u +%H:%M:%SZ)"
  pkill -f release/feed-api; sleep 1
  psql -qX -d postgres -c "DROP DATABASE IF EXISTS feed_bench WITH (FORCE)" -c "CREATE DATABASE feed_bench TEMPLATE feed_seed" 2>/dev/null
  (DATABASE_URL="postgres://$(whoami)@localhost:5433/feed_bench" JWT_SECRET=million-users-challenge \
     HOST=127.0.0.1 PORT=3900 EXTRA_PORT=3901 nohup bash "$SUB/start.sh" > "$LT/results/server-$N.log" 2>&1 &)
  for _ in $(seq 30); do curl -sf "$BASE_URL/health" >/dev/null && break; sleep 1; done
  monitor > "results/monitor-$N.csv" &
  MON=$!
  echo "warm-up: $((N / 10)) users for ${WARMUP:-2m} (discarded)"
  k6 run --quiet -e VUS=$((N / 10)) -e RAMP_UP=30s -e DURATION="${WARMUP:-2m}" -e RAMP_DOWN=10s -e LABEL=warmup hold.js > "results/warmup-$N.log" 2>&1
  sleep 30
  ./run-holds.sh "$N"
  kill "$MON" 2>/dev/null
  echo "server errors logged: $(grep -c '\[error\]' "results/server-$N.log")"
done
pkill -f release/feed-api
