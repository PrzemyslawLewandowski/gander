FROM rust:1-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libgstreamer1.0-dev \
    libgstreamer-plugins-base1.0-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/core ./crates/core
COPY crates/video-worker ./crates/video-worker
# Minimal placeholder for tui member so workspace manifest resolves without TUI deps.
RUN mkdir -p crates/tui/src && \
    printf '[package]\nname = "gander-tui"\nversion = "0.1.0"\nedition = "2024"\n[dependencies]\n' > crates/tui/Cargo.toml && \
    printf 'fn main() {}\n' > crates/tui/src/main.rs

RUN cargo build --release -p gander-video-worker

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    xvfb \
    x11-xserver-utils \
    xdotool \
    python3 \
    libx11-6 \
    libgstreamer1.0-0 \
    gstreamer1.0-plugins-base \
    gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-bad \
    gstreamer1.0-plugins-ugly \
    gstreamer1.0-libav \
    gstreamer1.0-x \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/gander-video-worker /usr/local/bin/gander-video-worker
COPY tests/docker/xvfb_roundtrip.py /usr/local/bin/xvfb_roundtrip.py

CMD ["python3", "/usr/local/bin/xvfb_roundtrip.py"]
