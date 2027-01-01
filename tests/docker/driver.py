#!/usr/bin/env python3
"""Docker Compose network integration test suite for `gander --headless`."""

from __future__ import annotations

import json
import queue
import subprocess
import sys
import threading
import time
from typing import Any

RELAY_URL = "http://172.30.0.10:3340"
IP_A_WAN = "172.30.0.11"
IP_B_WAN = "172.30.0.12"
IP_A_LAN = "172.31.3.11"
IP_B_LAN = "172.31.3.12"


def _exec_cmd(target: str | list[str], service: str, interactive: bool = False) -> list[str]:
    if isinstance(target, list) and len(target) == 2 and target[0] == "--prefix":
        cmd = ["docker", "exec"]
        if interactive:
            cmd.append("-i")
        cmd.append(f"{target[1]}{service}")
        return cmd

    files = [target] if isinstance(target, str) else target
    cmd = ["docker", "compose"]
    for f in files:
        cmd.extend(["-f", f])
    cmd.extend(["exec", "-T"])
    if interactive:
        cmd.append("-i")
    cmd.append(service)
    return cmd


def docker_exec(compose_file: str | list[str], service: str, cmd: str, check: bool = True) -> str:
    res = subprocess.run(
        [*_exec_cmd(compose_file, service), "sh", "-c", cmd],
        capture_output=True,
        text=True,
    )
    if check and res.returncode != 0:
        raise RuntimeError(f"[{service}] `{cmd}` failed ({res.returncode}): {res.stderr.strip()}")
    return res.stdout.strip()


def reset_net(compose_file: str, service: str) -> None:
    docker_exec(
        compose_file,
        service,
        "iptables -F; iptables -X; tc qdisc del dev eth0 root 2>/dev/null || true; "
        "tc qdisc del dev eth1 root 2>/dev/null || true",
    )


def wipe_state(compose_file: str, service: str) -> None:
    docker_exec(compose_file, service, "rm -rf /root/.config/gander /root/.local/share/gander")


class HeadlessPeer:
    """Interactive handle to `gander --headless` running inside a Docker container."""

    def __init__(self, compose_file: str | list[str], service: str, args: list[str]) -> None:
        self.service = service
        self.proc = subprocess.Popen(
            [
                *_exec_cmd(compose_file, service, interactive=True),
                "gander",
                "--headless",
                *args,
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.events: queue.Queue[dict[str, Any]] = queue.Queue()
        self.buffered: list[dict[str, Any]] = []
        self.last_conn_state: str | None = None
        self._reader = threading.Thread(target=self._read_stdout, daemon=True)
        self._reader.start()

    def _read_stdout(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                ev = json.loads(line)
                if ev.get("event") == "conn_state":
                    self.last_conn_state = ev.get("state")
                self.events.put(ev)
            except json.JSONDecodeError:
                self.events.put({"event": "raw", "line": line})

    def send(self, cmd: str) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(cmd + "\n")
        self.proc.stdin.flush()

    def wait_for(self, pred, timeout: float = 15.0, desc: str = "event") -> dict[str, Any]:
        for idx, ev in enumerate(self.buffered):
            if pred(ev):
                return self.buffered.pop(idx)

        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"[{self.service}] timed out waiting for {desc}; saw: {self.buffered[-6:]}"
                )
            try:
                ev = self.events.get(timeout=min(remaining, 0.5))
                if pred(ev):
                    return ev
                self.buffered.append(ev)
            except queue.Empty:
                if self.proc.poll() is not None:
                    err = self.proc.stderr.read() if self.proc.stderr else ""
                    raise RuntimeError(
                        f"[{self.service}] exited early ({self.proc.returncode}) waiting for {desc}: {err}"
                    )

    def drain_events(self) -> list[dict[str, Any]]:
        out = []
        while True:
            try:
                out.append(self.events.get_nowait())
            except queue.Empty:
                return out

    def close(self) -> None:
        if self.proc.poll() is None:
            try:
                self.send("quit")
                self.proc.wait(timeout=3)
            except Exception:
                self.proc.kill()
                self.proc.wait()


def pair_peers(compose_file: str, svc_a: str, svc_b: str) -> tuple[str, str]:
    id_a = docker_exec(compose_file, svc_a, "gander --id")
    id_b = docker_exec(compose_file, svc_b, "gander --id")
    docker_exec(compose_file, svc_a, f"gander --add {id_b} {svc_b}")
    docker_exec(compose_file, svc_b, f"gander --add {id_a} {svc_a}")
    return id_a, id_b


def scenario_1_airgapped_mdns(cf: str) -> None:
    print("==> Scenario 1: Air-Gapped LAN (No Internet, mDNS Only)")
    for s in ("peer-a", "peer-b"):
        reset_net(cf, s)
        wipe_state(cf, s)
    pair_peers(cf, "peer-a", "peer-b")

    a = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-relay"])
    b = HeadlessPeer(cf, "peer-b", ["--no-n0", "--no-relay"])
    try:
        a.wait_for(lambda e: e.get("event") == "ready", desc="peer-a ready")
        b.wait_for(lambda e: e.get("event") == "ready", desc="peer-b ready")

        a.wait_for(lambda e: e.get("event") == "session_ready", desc="mDNS session_ready on A")
        b.wait_for(lambda e: e.get("event") == "session_ready", desc="mDNS session_ready on B")
        if a.last_conn_state != "Connected P2P":
            a.wait_for(
                lambda e: e.get("event") == "conn_state" and e.get("state") == "Connected P2P",
                desc="DirectP2p on A",
            )

        a.send("chat hello over airgapped mDNS")
        b.wait_for(
            lambda e: e.get("event") == "incoming_chat"
            and e.get("body") == "hello over airgapped mDNS",
            desc="B receives mDNS chat",
        )
        a.wait_for(lambda e: e.get("event") == "ack" and e.get("outbox") == 0, desc="A receives Ack")
    finally:
        a.close()
        b.close()
    print("    PASS")


def scenario_2_forced_relay(cf: str) -> None:
    print("==> Scenario 2: Strict Firewall / Forced Local Relay")
    for s in ("peer-a", "peer-b"):
        reset_net(cf, s)
        wipe_state(cf, s)
    pair_peers(cf, "peer-a", "peer-b")

    # Drop all direct IP traffic between peer-a and peer-b on both interfaces; allow relay (172.30.0.10).
    docker_exec(cf, "peer-a", f"iptables -A INPUT -s {IP_B_WAN} -j DROP; iptables -A INPUT -s {IP_B_LAN} -j DROP")
    docker_exec(cf, "peer-b", f"iptables -A INPUT -s {IP_A_WAN} -j DROP; iptables -A INPUT -s {IP_A_LAN} -j DROP")

    a = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-mdns", "--relay-url", RELAY_URL])
    b = HeadlessPeer(cf, "peer-b", ["--no-n0", "--no-mdns", "--relay-url", RELAY_URL])
    try:
        a.wait_for(lambda e: e.get("event") == "ready", desc="A ready")
        b.wait_for(lambda e: e.get("event") == "ready", desc="B ready")

        # Give A a relay-only EndpointAddr hint for B.
        b.send("addr")
        b_addr = b.wait_for(lambda e: e.get("event") == "local_addr", desc="B local_addr")["addr"]
        relay_only_addr = json.dumps({"id": b_addr["id"], "addrs": [{"Relay": RELAY_URL}]})
        a.send(f"connect-addr {relay_only_addr}")

        a.wait_for(lambda e: e.get("event") == "session_ready", desc="relay session_ready on A")
        b.wait_for(lambda e: e.get("event") == "session_ready", desc="relay session_ready on B")
        if a.last_conn_state != "Relay":
            a.wait_for(
                lambda e: e.get("event") == "conn_state" and e.get("state") == "Relay",
                desc="ConnState::Relay on A",
            )

        a.send("chat relayed through local iroh-relay")
        b.wait_for(
            lambda e: e.get("event") == "incoming_chat"
            and e.get("body") == "relayed through local iroh-relay",
            desc="B receives relayed chat",
        )
        a.wait_for(lambda e: e.get("event") == "ack" and e.get("outbox") == 0, desc="A acked over relay")
    finally:
        a.close()
        b.close()
    print("    PASS")


def scenario_3_relay_to_direct_upgrade(cf: str) -> None:
    print("==> Scenario 3: Live Relay -> Direct P2P Upgrade")
    for s in ("peer-a", "peer-b"):
        reset_net(cf, s)
        wipe_state(cf, s)
    pair_peers(cf, "peer-a", "peer-b")

    docker_exec(cf, "peer-a", f"iptables -A INPUT -s {IP_B_WAN} -j DROP; iptables -A INPUT -s {IP_B_LAN} -j DROP")
    docker_exec(cf, "peer-b", f"iptables -A INPUT -s {IP_A_WAN} -j DROP; iptables -A INPUT -s {IP_A_LAN} -j DROP")

    a = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-mdns", "--relay-url", RELAY_URL])
    b = HeadlessPeer(cf, "peer-b", ["--no-n0", "--no-mdns", "--relay-url", RELAY_URL])
    try:
        a.wait_for(lambda e: e.get("event") == "ready", desc="A ready")
        b.wait_for(lambda e: e.get("event") == "ready", desc="B ready")

        b.send("addr")
        b_addr = b.wait_for(lambda e: e.get("event") == "local_addr", desc="B local_addr")["addr"]
        if not any("Relay" in addr for addr in b_addr.get("addrs", [])):
            b_addr.setdefault("addrs", []).append({"Relay": RELAY_URL})
        a.send(f"connect-addr {json.dumps(b_addr)}")

        a.wait_for(lambda e: e.get("event") == "session_ready", desc="initial relay session_ready")
        if a.last_conn_state != "Relay":
            a.wait_for(
                lambda e: e.get("event") == "conn_state" and e.get("state") == "Relay",
                desc="starts in Relay",
            )

        # Open direct UDP path mid-session.
        reset_net(cf, "peer-a")
        reset_net(cf, "peer-b")

        a.wait_for(
            lambda e: e.get("event") == "conn_state" and e.get("state") == "Connected P2P",
            timeout=20.0,
            desc="live upgrade to Connected P2P",
        )

        a.send("chat after p2p upgrade")
        b.wait_for(
            lambda e: e.get("event") == "incoming_chat" and e.get("body") == "after p2p upgrade",
            desc="chat works post-upgrade",
        )
        a.wait_for(lambda e: e.get("event") == "ack" and e.get("outbox") == 0, desc="ack works post-upgrade")
    finally:
        a.close()
        b.close()
    print("    PASS")


def scenario_4_congested_netem(cf: str) -> None:
    print("==> Scenario 4: Congested Link (tc netem 15% loss, 180ms+-40ms jitter, 1Mbps)")
    for s in ("peer-a", "peer-b"):
        reset_net(cf, s)
        wipe_state(cf, s)
    pair_peers(cf, "peer-a", "peer-b")

    a = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-relay"])
    b = HeadlessPeer(cf, "peer-b", ["--no-n0", "--no-relay"])
    try:
        a.wait_for(lambda e: e.get("event") == "ready")
        b.wait_for(lambda e: e.get("event") == "ready")
        a.wait_for(lambda e: e.get("event") == "session_ready")
        b.wait_for(lambda e: e.get("event") == "session_ready")

        # Apply heavy cellular impairment on peer-a's LAN NIC.
        for dev in ("eth0", "eth1"):
            docker_exec(
                cf,
                "peer-a",
                f"tc qdisc add dev {dev} root netem delay 180ms 40ms loss 15% rate 1mbit 2>/dev/null || true",
            )

        # Blast 40 x 40 KiB video frames (~1.6 MB) while sending chat concurrently.
        a.send("stream-video 40 40960 10")
        a.send("chat urgent msg during video congestion")

        b.wait_for(
            lambda e: e.get("event") == "incoming_chat"
            and e.get("body") == "urgent msg during video congestion",
            timeout=20.0,
            desc="chat delivered despite video congestion",
        )
        a.wait_for(lambda e: e.get("event") == "ack" and e.get("outbox") == 0, timeout=20.0, desc="chat acked")
        a.wait_for(lambda e: e.get("event") == "stream_done", timeout=20.0, desc="stream_done")

        a.send("stats")
        stats = a.wait_for(lambda e: e.get("event") == "stats", desc="A stats")
        total_sent = stats["tx_stream"] + stats["tx_dgram"]
        assert total_sent >= 1, f"expected video frames sent, got {stats}"
        print(
            f"    metrics: tx_stream={stats['tx_stream']} tx_dgram={stats['tx_dgram']} "
            f"tx_dropped={stats['tx_dropped']} bytes_tx={stats['bytes_tx']}"
        )
    finally:
        a.close()
        b.close()
    print("    PASS")


def scenario_5_blackout_restart_outbox(cf: str) -> None:
    print("==> Scenario 5: Blackout + Process Restart Outbox Recovery & Deduplication")
    for s in ("peer-a", "peer-b"):
        reset_net(cf, s)
        wipe_state(cf, s)
    pair_peers(cf, "peer-a", "peer-b")

    # Blackhole peer-b completely.
    docker_exec(cf, "peer-b", f"iptables -A INPUT -s {IP_A_WAN} -j DROP; iptables -A INPUT -s {IP_A_LAN} -j DROP")
    docker_exec(cf, "peer-a", f"iptables -A INPUT -s {IP_B_WAN} -j DROP; iptables -A INPUT -s {IP_B_LAN} -j DROP")

    a = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-relay"])
    try:
        a.wait_for(lambda e: e.get("event") == "ready")
        a.send("chat offline msg 1")
        a.wait_for(lambda e: e.get("event") == "queued" and e.get("outbox") == 1)
        a.send("chat offline msg 2")
        a.wait_for(lambda e: e.get("event") == "queued" and e.get("outbox") == 2)
    finally:
        a.close()

    # Restart peer-a from disk and verify Outbox=2 was reconstructed from history.jsonl.
    a2 = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-relay"])
    b = HeadlessPeer(cf, "peer-b", ["--no-n0", "--no-relay"])
    try:
        ready = a2.wait_for(lambda e: e.get("event") == "ready", desc="A2 ready")
        assert ready["outbox"] == 2, f"expected outbox=2 on restart, got {ready}"
        b.wait_for(lambda e: e.get("event") == "ready")

        # Heal the network partition.
        reset_net(cf, "peer-a")
        reset_net(cf, "peer-b")

        b.wait_for(
            lambda e: e.get("event") == "incoming_chat" and e.get("body") == "offline msg 1",
            timeout=20.0,
            desc="B receives offline msg 1",
        )
        b.wait_for(
            lambda e: e.get("event") == "incoming_chat" and e.get("body") == "offline msg 2",
            timeout=20.0,
            desc="B receives offline msg 2",
        )
        a2.wait_for(
            lambda e: e.get("event") == "ack" and e.get("outbox") == 0,
            timeout=20.0,
            desc="A2 outbox drained to 0",
        )
    finally:
        a2.close()
        b.close()
    print("    PASS")


def scenario_6_rogue_peer_rejection(cf: str) -> None:
    print("==> Scenario 6: Rogue Peer Spoof / Unauthorized Rejection")
    for s in ("peer-a", "peer-b", "rogue-peer"):
        reset_net(cf, s)
        wipe_state(cf, s)
    id_a, _ = pair_peers(cf, "peer-a", "peer-b")
    docker_exec(cf, "rogue-peer", f"gander --add {id_a} target")

    a = HeadlessPeer(cf, "peer-a", ["--no-n0", "--no-relay"])
    b = HeadlessPeer(cf, "peer-b", ["--no-n0", "--no-relay"])
    rogue = HeadlessPeer(cf, "rogue-peer", ["--no-n0", "--no-relay"])
    try:
        a.wait_for(lambda e: e.get("event") == "ready")
        b.wait_for(lambda e: e.get("event") == "ready")
        rogue_ready = rogue.wait_for(lambda e: e.get("event") == "ready")
        rogue_id = rogue_ready["id"]

        a.wait_for(
            lambda e: e.get("event") == "contact_request"
            and e.get("peer_id") == rogue_id,
            timeout=20.0,
            desc="A rejects unknown rogue-peer into contact_request",
        )

        # Legitimate peer-b session still connects and chats normally.
        a.wait_for(lambda e: e.get("event") == "session_ready", timeout=20.0)
        b.wait_for(lambda e: e.get("event") == "session_ready", timeout=20.0)
        b.send("chat legitimate peer unaffected")
        a.wait_for(
            lambda e: e.get("event") == "incoming_chat"
            and e.get("body") == "legitimate peer unaffected",
            desc="A receives legitimate chat",
        )
    finally:
        rogue.close()
        a.close()
        b.close()
    print("    PASS")


def main() -> int:
    if len(sys.argv) < 2:
        print(
            "Usage: driver.py <compose.yml> [override.yml ...] | --prefix <name->",
            file=sys.stderr,
        )
        return 2
    cf = sys.argv[1:]

    scenarios = [
        scenario_1_airgapped_mdns,
        scenario_2_forced_relay,
        scenario_3_relay_to_direct_upgrade,
        scenario_4_congested_netem,
        scenario_5_blackout_restart_outbox,
        scenario_6_rogue_peer_rejection,
    ]
    for fn in scenarios:
        fn(cf)

    print("\nAll 6 Docker Compose network integration scenarios PASSED.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
