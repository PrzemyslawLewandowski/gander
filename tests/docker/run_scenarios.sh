#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_FILE="${SCRIPT_DIR}/compose.yml"

cleanup() {
  echo "[docker-test] Tearing down compose stack..."
  docker compose -f "$COMPOSE_FILE" down -v --remove-orphans >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "[docker-test] Building and starting Docker Compose network topology..."
docker compose -f "$COMPOSE_FILE" up -d --build

echo "[docker-test] Running 6 network integration scenarios..."
python3 "${SCRIPT_DIR}/driver.py" "$COMPOSE_FILE"
