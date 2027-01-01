#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
COMPOSE_BASE="${SCRIPT_DIR}/compose.yml"
COMPOSE_I586="${SCRIPT_DIR}/compose.i586.yml"
REQUESTED_CPU="${QEMU_CPU:-athlon,-sse,-sse2}"

case "$REQUESTED_CPU" in
  both) CPUS=("athlon,-sse,-sse2" "pentium2") ;;
  *) CPUS=("$REQUESTED_CPU") ;;
esac

USE_COMPOSE=0
if docker compose version >/dev/null 2>&1; then
  USE_COMPOSE=1
fi

PREFIX="gander-i586-"
WAN_NET="${PREFIX}wan"
LAN_NET="${PREFIX}lan"
IMG_RELAY="gander-test-relay:latest"
IMG_AMD64="gander-test-amd64:latest"
IMG_I586="gander-test-i586:latest"

cleanup() {
  echo "[qemu-i586] Tearing down test topology..."
  if [[ "$USE_COMPOSE" -eq 1 ]]; then
    docker compose -f "$COMPOSE_BASE" -f "$COMPOSE_I586" down -v --remove-orphans >/dev/null 2>&1 || true
  else
    for svc in peer-a peer-b rogue-peer relay; do
      docker rm -f "${PREFIX}${svc}" >/dev/null 2>&1 || true
    done
    docker network rm "$WAN_NET" "$LAN_NET" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

exec_peer_a() {
  if [[ "$USE_COMPOSE" -eq 1 ]]; then
    docker compose -f "$COMPOSE_BASE" -f "$COMPOSE_I586" exec -T peer-a "$@"
  else
    docker exec "${PREFIX}peer-a" "$@"
  fi
}

run_canary() {
  local cpu="$1"
  local bin="$2"
  local expect_sigill="$3"

  local rc=0
  exec_peer_a /usr/bin/qemu-i386-static -cpu "$cpu" "/usr/local/libexec/${bin}" >/dev/null 2>&1 || rc=$?

  if [[ "$expect_sigill" == "yes" ]]; then
    if [[ "$rc" -ne 132 ]]; then
      echo "[qemu-i586] FAIL: ${bin} under -cpu ${cpu} exited ${rc}, expected 132 (SIGILL)" >&2
      exit 1
    fi
    echo "[qemu-i586] Canary OK: ${bin} hit SIGILL (132) under -cpu ${cpu}"
  else
    if [[ "$rc" -ne 0 ]]; then
      echo "[qemu-i586] FAIL: ${bin} under -cpu ${cpu} exited ${rc}, expected 0" >&2
      exit 1
    fi
    echo "[qemu-i586] Canary OK: ${bin} exited 0 under -cpu ${cpu}"
  fi
}

start_peer_a_plain() {
  local cpu="$1"
  docker rm -f "${PREFIX}peer-a" >/dev/null 2>&1 || true
  docker run -d --name "${PREFIX}peer-a" \
    --cap-add NET_ADMIN \
    -e "QEMU_CPU=${cpu}" \
    --network "$WAN_NET" --ip 172.30.0.11 \
    "$IMG_I586" >/dev/null
  docker network connect --ip 172.31.3.11 "$LAN_NET" "${PREFIX}peer-a"
}

echo "[qemu-i586] Building mixed topology (peer-a: i586 crypto-openssl under QEMU, others: x86_64 crypto-ring)..."
if [[ "$USE_COMPOSE" -eq 1 ]]; then
  QEMU_CPU="${CPUS[0]}" docker compose -f "$COMPOSE_BASE" -f "$COMPOSE_I586" up -d --build
else
  echo "[qemu-i586] docker compose plugin not found; using plain docker build/network/run."
  docker build -t "$IMG_RELAY" -f "${SCRIPT_DIR}/relay.Dockerfile" "$REPO_ROOT"
  docker build -t "$IMG_AMD64" -f "${SCRIPT_DIR}/Dockerfile" "$REPO_ROOT"
  docker build -t "$IMG_I586" -f "${SCRIPT_DIR}/i586.Dockerfile" "$REPO_ROOT"

  docker network create --subnet 172.30.0.0/24 "$WAN_NET" >/dev/null
  docker network create --internal --subnet 172.31.3.0/24 "$LAN_NET" >/dev/null

  docker run -d --name "${PREFIX}relay" \
    --network "$WAN_NET" --ip 172.30.0.10 \
    "$IMG_RELAY" >/dev/null

  for spec in "peer-b:172.30.0.12:172.31.3.12" "rogue-peer:172.30.0.13:172.31.3.13"; do
    IFS=: read -r svc wan_ip lan_ip <<< "$spec"
    docker run -d --name "${PREFIX}${svc}" \
      --cap-add NET_ADMIN \
      --network "$WAN_NET" --ip "$wan_ip" \
      "$IMG_AMD64" >/dev/null
    docker network connect --ip "$lan_ip" "$LAN_NET" "${PREFIX}${svc}"
  done
fi

for cpu in "${CPUS[@]}"; do
  echo ""
  echo "================================================================"
  echo "[qemu-i586] Running pre-SSE2 integration suite with QEMU_CPU=${cpu}"
  echo "================================================================"

  if [[ "$USE_COMPOSE" -eq 1 ]]; then
    QEMU_CPU="$cpu" docker compose -f "$COMPOSE_BASE" -f "$COMPOSE_I586" up -d --no-build --force-recreate peer-a
  else
    start_peer_a_plain "$cpu"
  fi

  run_canary "$cpu" canary-sse2 yes
  if [[ "$cpu" == *"pentium3"* ]]; then
    run_canary "$cpu" canary-sse1 no
  else
    run_canary "$cpu" canary-sse1 yes
  fi

  if [[ "$USE_COMPOSE" -eq 1 ]]; then
    python3 "${SCRIPT_DIR}/driver.py" "$COMPOSE_BASE" "$COMPOSE_I586"
  else
    python3 "${SCRIPT_DIR}/driver.py" --prefix "$PREFIX"
  fi
done

echo ""
echo "[qemu-i586] All requested CPU profiles passed: ${CPUS[*]}"
