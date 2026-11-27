#!/usr/bin/env bash
# A/B for Postgres pipelining (DB_PIPELINE) with a network delay between the server and Postgres, in Docker:
#   server CPUs 0-3, Postgres 4-6 (mu-pg), one closed-loop mload (no think time) on 7-9.
# The delay is added with tc netem on mu-pg's outgoing traffic (its only client is the server), so every
# server <-> Postgres round trip gets DELAY longer, like a database on another machine. Removed at the end.
#
#   ./pipeline-ab.sh "0 250us 1ms" "1 4 16"        # delays, pipeline depths
set -uo pipefail
DELAYS="${1:-0 250us 1ms}"; DEPTHS="${2:-1 4 16}"
USERS="${USERS:-256}"; HOLD="${HOLD:-30s}"; RAMP="${RAMP:-5s}"
THINK="${THINK:-0}"   # 0: closed loop (Postgres saturated); 2.5: realistic users (Postgres has room)
LG_DIR="$(cd "$(dirname "$0")" && pwd)/lg"
OUT="$(cd "$(dirname "$0")/.." && pwd)/results"; mkdir -p "$OUT"
PG_PID=$(docker inspect -f '{{.State.Pid}}' mu-pg)
netem() { docker run --rm --privileged --pid=host debian:bookworm-slim nsenter -t 1 -m -- nsenter -t "$PG_PID" -n tc "$@"; }
cleanup() { netem qdisc del dev eth0 root 2>/dev/null; docker rm -f mu-app >/dev/null 2>&1; }
trap cleanup EXIT
docker update --cpuset-cpus 4-6 mu-pg >/dev/null

echo "delay,depth,req_s,p50_ms,p95_ms,p99_ms,errors,server_cpu_pct,pg_cpu_pct,server_us_per_req,pg_us_per_req,queries_per_round_trip,queries_per_sync"
for delay in $DELAYS; do
  netem qdisc del dev eth0 root 2>/dev/null
  [ "$delay" != 0 ] && netem qdisc add dev eth0 root netem delay "$delay"
  for depth in $DEPTHS; do
    docker exec mu-pg psql -U feed -d postgres -qX -c "DROP DATABASE IF EXISTS feed WITH (FORCE)" -c "CREATE DATABASE feed TEMPLATE feed_seed" 2>/dev/null
    docker rm -f mu-app >/dev/null 2>&1
    docker run -d --name mu-app --network mu-net --cpuset-cpus 0-3 --ulimit nofile=1048576:1048576 \
      -e DATABASE_URL=postgres://feed@mu-pg:5432/feed -e JWT_SECRET=million-users-challenge -e HOST=0.0.0.0 \
      -e PORT=3900 -e EXTRA_PORT=3901 -e DB_PIPELINE="$depth" -e DB_STATS=1 mu-app >/dev/null
    sleep 2
    APP_IP=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' mu-app)
    tag="pipe-$delay-$depth-u$USERS-t$THINK"
    # CPU: two docker stats samples in the middle of the hold.
    ( sleep 15; docker stats --no-stream --format '{{.Name}} {{.CPUPerc}}' mu-app mu-pg; sleep 8;
      docker stats --no-stream --format '{{.Name}} {{.CPUPerc}}' mu-app mu-pg ) > "$OUT/$tag-cpu.txt" &
    docker run --rm --network mu-net --cpuset-cpus 7-9 --ulimit nofile=1048576:1048576 \
      -v "$LG_DIR":/lg:ro -v "$OUT":/out debian:bookworm-slim \
      /lg/mload -target "$APP_IP" -ports 3900,3901 -users "$USERS" -ramp "$RAMP" -hold "$HOLD" -gzip -think-scale "$THINK" \
        -tokens /lg/tokens.json -out "/out/$tag.json" > "$OUT/$tag.log" 2>&1
    wait
    docker logs mu-app > "$OUT/$tag-server.log" 2>&1
    cpu() { awk -v n="$1" '$1==n {gsub("%","",$2); s+=$2; c++} END {printf "%.0f", s/c}' "$OUT/$tag-cpu.txt"; }
    sc=$(cpu mu-app); pc=$(cpu mu-pg)
    db=$(grep '^\[db\]' "$OUT/$tag-server.log" | tail -2 | head -1)
    qrt=$(echo "$db" | sed -E 's/.* ([0-9.]+) queries per round trip.*/\1/'); qs=$(echo "$db" | sed -E 's/.* ([0-9.]+) queries per Sync.*/\1/')
    jq -r --arg d "$delay" --arg k "$depth" --arg sc "$sc" --arg pc "$pc" --arg qrt "$qrt" --arg qs "$qs" \
      '[$d, $k, (.req_per_s|round), (.p50_ms*100|round/100), (.p95_ms*100|round/100), (.p99_ms*100|round/100), .fails,
        $sc, $pc, (($sc|tonumber)*10000/.req_per_s|round), (($pc|tonumber)*10000/.req_per_s|round), $qrt, $qs] | @csv' \
      "$OUT/$tag.json" | tr -d '"'
  done
done
