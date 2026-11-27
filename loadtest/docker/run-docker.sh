#!/usr/bin/env bash
# A 5-minute load test inside Docker Desktop's Linux VM on the Mac, with the challenge's own load generator (mload):
#   mu-pg  : Postgres 16, CPUs 4-6 (started once, seeded with seed/make-seed.sh, see JOURNAL / REPORT)
#   mu-app : the server (image mu-app, built from loadtest/docker/Dockerfile), CPUs 0-3 (like the ranked 4-core score)
#   mu-lg* : mload, CPUs 7-9, LGS containers (default 3, one per CPU), each with its own IP and a widened port range
# Every run: fresh copy of feed_seed, fresh server container. Shape: RAMP (60 s) + HOLD (4 min) = 5 minutes.
# docker stats is recorded every 10 s.
#
#   ./run-docker.sh 100000        (mload + tokens from loadtest/docker/lg, or LG_DIR=...)
set -uo pipefail
USERS="${1:?usage: run-docker.sh USERS}"
RAMP="${RAMP:-60s}"; HOLD="${HOLD:-4m}"
# CPU split (Docker VM has 10): APP_CPUS=0-1 PG_CPUS=2-4 LG_FIRST=5 for a 2-core server, for example.
APP_CPUS="${APP_CPUS:-0-3}"; PG_CPUS="${PG_CPUS:-4-6}"; LG_FIRST="${LG_FIRST:-7}"; LG_N=$(( 10 - LG_FIRST ))
LG_DIR="${LG_DIR:-$(cd "$(dirname "$0")" && pwd)/lg}"   # mload (linux build) + tokens.json, gitignored
[ -x "$LG_DIR/mload" ] && [ -f "$LG_DIR/tokens.json" ] || { echo "missing $LG_DIR/mload or tokens.json"; exit 1; }
LT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$LT/results"; mkdir -p "$OUT"
TAG="docker-$USERS"

echo "== fresh database and server ($(date -u +%H:%M:%SZ))"
docker update --cpuset-cpus "$PG_CPUS" mu-pg >/dev/null
docker exec mu-pg psql -U feed -d postgres -qX -c "DROP DATABASE IF EXISTS feed WITH (FORCE)" -c "CREATE DATABASE feed TEMPLATE feed_seed"
docker rm -f mu-app mu-lg >/dev/null 2>&1
docker run -d --name mu-app --network mu-net --cpuset-cpus "$APP_CPUS" \
  --ulimit nofile=1048576:1048576 --sysctl net.core.somaxconn=65535 --sysctl net.ipv4.tcp_max_syn_backlog=65535 \
  -e DATABASE_URL=postgres://feed@mu-pg:5432/feed -e JWT_SECRET=million-users-challenge \
  -e HOST=0.0.0.0 -e PORT=3900 -e EXTRA_PORT=3901 mu-app >/dev/null
APP_IP=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' mu-app)
for _ in $(seq 30); do
  docker run --rm --network mu-net debian:bookworm-slim bash -c \
    "exec 3<>/dev/tcp/$APP_IP/3900 && printf 'GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n' >&3 && cat <&3" 2>/dev/null \
    | grep -q '"status":"ok"' && break
  sleep 1
done
echo "server up at $APP_IP: $(docker logs mu-app 2>&1 | head -1 | cut -c1-160)"

LGS="${LGS:-3}"   # load generators: one container (own IP, own ~64k client ports) per CPU from LG_FIRST to 9
LG_NAMES=$(for i in $(seq 0 $((LGS - 1))); do printf 'mu-lg%s ' "$i"; done)
( echo "time,container,cpu_pct,mem"
  while sleep 10; do
    docker stats --no-stream --format '{{.Name}},{{.CPUPerc}},{{.MemUsage}}' mu-app mu-pg $LG_NAMES 2>/dev/null \
      | sed "s/^/$(date -u +%H:%M:%S),/"
  done ) > "$OUT/monitor-$TAG.csv" &
MON=$!

# Why several generators: one client IP has ~64k ports; past ~65k connections Linux's connect() spends most of
# its time hunting for a free port and the generator stalls (seen twice at 65k with one generator).
echo "== server CPUs $APP_CPUS, Postgres $PG_CPUS, generators $LG_FIRST-9"
echo "== $USERS users on $LGS generators: $RAMP ramp + $HOLD hold ($(date -u +%H:%M:%SZ))"
START=$(( ($(date +%s) + 8) * 1000 ))   # all generators start together
PER=$(( USERS / LGS )); PIDS=()
for i in $(seq 0 $((LGS - 1))); do
  n=$PER; [ "$i" -eq $((LGS - 1)) ] && n=$(( USERS - PER * (LGS - 1) ))
  cpus=$LG_FIRST-9   # more generators than CPUs: they share; otherwise one slice each
  [ "$LGS" -le "$LG_N" ] && cpus=$(( LG_FIRST + i * LG_N / LGS ))-$(( LG_FIRST + (i + 1) * LG_N / LGS - 1 ))
  docker run --rm --name "mu-lg$i" --network mu-net --cpuset-cpus "$cpus" \
    --ulimit nofile=1048576:1048576 --sysctl net.ipv4.ip_local_port_range="1024 65535" \
    -v "$LG_DIR":/lg:ro -v "$OUT":/out debian:bookworm-slim \
    /lg/mload -target "$APP_IP" -ports 3900,3901 -users "$n" -offset $(( PER * i )) -start "$START" \
      -ramp "$RAMP" -hold "$HOLD" -gzip -think-scale 2.5 -tokens /lg/tokens.json -out "/out/$TAG-lg$i.json" \
      > "$OUT/$TAG-lg$i.log" 2>&1 &
  PIDS+=($!)
done
wait "${PIDS[@]}"
grep -h RESULT "$OUT"/$TAG-lg*.log
docker run --rm -v "$LG_DIR":/lg:ro -v "$OUT":/out debian:bookworm-slim \
  sh -c "/lg/mload -merge -out /out/$TAG.json /out/$TAG-lg*.json" 2>&1 | tee "$OUT/$TAG.log" | grep RESULT
kill "$MON" 2>/dev/null
docker logs mu-app > "$OUT/server-$TAG.log" 2>&1
echo "server errors logged: $(grep -c '\[error\]' "$OUT/server-$TAG.log")"
