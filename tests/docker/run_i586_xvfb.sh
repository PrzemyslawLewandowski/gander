#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
IMAGE="gander-test-i586-xvfb:latest"
QEMU_CPU="${QEMU_CPU:-athlon,-sse,-sse2}"

echo "[i586-xvfb] Building self-contained i586 video-worker + Xvfb test image..."
docker build -t "$IMAGE" -f "${SCRIPT_DIR}/i586-xvfb.Dockerfile" "$REPO_ROOT"

echo "[i586-xvfb] Verifying SIGILL canaries under -cpu ${QEMU_CPU}..."
for bin in canary-sse2 canary-sse1; do
  rc=0
  docker run --rm --init "$IMAGE" /usr/bin/qemu-i386-static -cpu "$QEMU_CPU" "/usr/local/libexec/${bin}" >/dev/null 2>&1 || rc=$?
  if [[ "$QEMU_CPU" == *"pentium3"* && "$bin" == "canary-sse1" ]]; then
    if [[ "$rc" -ne 0 ]]; then
      echo "[i586-xvfb] FAIL: ${bin} under -cpu ${QEMU_CPU} exited ${rc}, expected 0" >&2
      exit 1
    fi
    echo "[i586-xvfb] Canary OK: ${bin} exited 0 under -cpu ${QEMU_CPU}"
  else
    if [[ "$rc" -ne 132 ]]; then
      echo "[i586-xvfb] FAIL: ${bin} under -cpu ${QEMU_CPU} exited ${rc}, expected 132 (SIGILL)" >&2
      exit 1
    fi
    echo "[i586-xvfb] Canary OK: ${bin} hit SIGILL (132) under -cpu ${QEMU_CPU}"
  fi
done

echo "[i586-xvfb] Running live Xvfb X11 TX/RX round-trip under QEMU_CPU=${QEMU_CPU}..."
docker run --rm -e "QEMU_CPU=${QEMU_CPU}" "$IMAGE"
