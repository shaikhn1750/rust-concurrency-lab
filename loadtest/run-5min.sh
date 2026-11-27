#!/usr/bin/env bash
# A 5-minute load test on the Mac: fresh copy of feed_seed + fresh server, then ONE hold of N users:
#   60 s ramp + 3 min 30 s hold + 30 s ramp-down = 5 minutes, judged on the whole run
#   (p95 < 500 ms, p99 < 1 s, errors < 1 %). A monitor records CPU/memory of k6, the server and Postgres every 10 s.
#
#   ./run-5min.sh 20000
set -uo pipefail
N="${1:?usage: run-5min.sh USERS}"
LT="$(cd "$(dirname "$0")" && pwd)"; SUB="$(cd "$LT/.." && pwd)"; ROOT="${CHALLENGE_DIR:-$SUB/../million-users-challenge}"   # checkout with seed/tokens.json
export PATH="/opt/homebrew/opt/postgresql@17/bin:$PATH" PGHOST="${PGHOST:-localhost}" PGPORT="${PGPORT:-5433}"
export BASE_URL=http://127.0.0.1:3900 BASE_URLS=http://127.0.0.1:3900,http://127.0.0.1:3901
export TOKENS_FILE="$ROOT/seed/tokens.json" RESULTS_DIR=results K6_NO_USAGE_REPORT=true
ulimit -n 90000
cd "$LT"; mkdir -p results
TAG="5min-$N"

pkill -f release/feed-api; sleep 1
psql -qX -d postgres -c "DROP DATABASE IF EXISTS feed_bench WITH (FORCE)" -c "CREATE DATABASE feed_bench TEMPLATE feed_seed" 2>/dev/null
(DATABASE_URL="postgres://$(whoami)@localhost:5433/feed_bench" JWT_SECRET=million-users-challenge \
   HOST=127.0.0.1 PORT=3900 EXTRA_PORT=3901 nohup bash "$SUB/start.sh" > "$LT/results/server-$TAG.log" 2>&1 &)
for _ in $(seq 30); do curl -sf "$BASE_URL/health" >/dev/null && break; sleep 1; done

( echo "time,k6_cpu,k6_mb,server_cpu,server_mb,postgres_cpu,postgres_mb,load1"
  while sleep 10; do
    k6=$(ps -A -o %cpu=,rss=,comm= | awk '$3 ~ /(^|\/)k6$/ {c+=$1; m+=$2} END {printf "%.0f,%.0f", c, m/1024}')
    sv=$(ps -A -o %cpu=,rss=,command= | awk '/release\/feed-api/ && !/awk/ {c+=$1; m+=$2} END {printf "%.0f,%.0f", c, m/1024}')
    pg=$(ps -A -o %cpu=,rss=,comm= | awk '$3 ~ /postgres/ {c+=$1; m+=$2} END {printf "%.0f,%.0f", c, m/1024}')
    echo "$(date -u +%H:%M:%S),$k6,$sv,$pg,$(sysctl -n vm.loadavg | awk '{print $2}')"
  done ) > "results/monitor-$TAG.csv" &
MON=$!

k6 run --quiet -e VUS="$N" -e RAMP_UP=60s -e DURATION=3m30s -e RAMP_DOWN=30s -e LABEL="$TAG" hold.js > "results/$TAG.log" 2>&1
rc=$?
kill "$MON" 2>/dev/null
pkill -f release/feed-api
echo "k6 exit $rc (0 = pass, 99 = criteria failed); server errors logged: $(grep -c '\[error\]' "results/server-$TAG.log")"
