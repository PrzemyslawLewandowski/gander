#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
IMAGE="gander-test-xvfb:latest"

echo "[xvfb-test] Building self-contained Xvfb test image..."
docker build -t "$IMAGE" -f "${SCRIPT_DIR}/xvfb.Dockerfile" "$REPO_ROOT"

echo "[xvfb-test] Running live Xvfb X11 TX/RX round-trip..."
docker run --rm "$IMAGE"
