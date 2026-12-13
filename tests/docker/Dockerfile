FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/core ./crates/core
COPY crates/tui ./crates/tui
# Minimal placeholder for video-worker member so workspace manifest resolves without GStreamer libs.
RUN mkdir -p crates/video-worker/src && \
    printf '[package]\nname = "gander-video-worker"\nversion = "0.1.0"\nedition = "2024"\n[dependencies]\n' > crates/video-worker/Cargo.toml && \
    printf 'fn main() {}\n' > crates/video-worker/src/main.rs

RUN cargo build --release -p gander-tui

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    iproute2 \
    iptables \
    iputils-ping \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/gander /usr/local/bin/gander

ENV HOME=/root \
    XDG_CONFIG_HOME=/root/.config \
    XDG_DATA_HOME=/root/.local/share

CMD ["sleep", "infinity"]
