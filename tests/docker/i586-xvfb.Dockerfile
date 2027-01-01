FROM --platform=linux/amd64 debian:bookworm-slim AS qemu

RUN apt-get update && apt-get install -y --no-install-recommends \
    qemu-user-static \
    && rm -rf /var/lib/apt/lists/*

FROM --platform=linux/amd64 rust:1-slim-bookworm AS builder

RUN dpkg --add-architecture i386 && \
    apt-get update && apt-get install -y --no-install-recommends \
    gcc-i686-linux-gnu \
    libc6-dev-i386-cross \
    libssl-dev:i386 \
    libgstreamer1.0-dev:i386 \
    libgstreamer-plugins-base1.0-dev:i386 \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add i586-unknown-linux-gnu

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/core ./crates/core
COPY crates/video-worker ./crates/video-worker
# Minimal placeholder for tui member so workspace manifest resolves without TUI deps.
RUN mkdir -p crates/tui/src && \
    printf '[package]\nname = "gander-tui"\nversion = "0.1.0"\nedition = "2024"\n[features]\ndefault = ["crypto-ring"]\ncrypto-ring = []\ncrypto-openssl = []\n[dependencies]\n' > crates/tui/Cargo.toml && \
    printf 'fn main() {}\n' > crates/tui/src/main.rs

ENV CC_i586_unknown_linux_gnu=i686-linux-gnu-gcc \
    AR_i586_unknown_linux_gnu=i686-linux-gnu-ar \
    CARGO_TARGET_I586_UNKNOWN_LINUX_GNU_LINKER=i686-linux-gnu-gcc \
    PKG_CONFIG_ALLOW_CROSS=1 \
    PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig

RUN cargo build --release --target i586-unknown-linux-gnu \
    -p gander-video-worker --no-default-features --features crypto-openssl

RUN mkdir -p /out && \
    printf 'int main(void) { __asm__ __volatile__(".byte 0x66, 0x0f, 0x57, 0xc0"); return 0; }\n' > /tmp/canary-sse2.c && \
    printf 'int main(void) { __asm__ __volatile__(".byte 0x0f, 0x57, 0xc0"); return 0; }\n' > /tmp/canary-sse1.c && \
    i686-linux-gnu-gcc -march=i586 -mno-sse -mno-sse2 -O0 /tmp/canary-sse2.c -o /out/canary-sse2 && \
    i686-linux-gnu-gcc -march=i586 -mno-sse -mno-sse2 -O0 /tmp/canary-sse1.c -o /out/canary-sse1

FROM --platform=linux/386 i386/debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    xvfb \
    x11-xserver-utils \
    xdotool \
    python3 \
    libx11-6 \
    libssl3 \
    libgstreamer1.0-0 \
    gstreamer1.0-plugins-base \
    gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-bad \
    gstreamer1.0-plugins-ugly \
    gstreamer1.0-libav \
    gstreamer1.0-x \
    && rm -rf /var/lib/apt/lists/*

COPY --from=qemu /usr/bin/qemu-i386-static /usr/bin/qemu-i386-static
COPY --from=builder /src/target/i586-unknown-linux-gnu/release/gander-video-worker /usr/local/libexec/gander-video-worker-i586
COPY --from=builder /out/canary-sse2 /usr/local/libexec/canary-sse2
COPY --from=builder /out/canary-sse1 /usr/local/libexec/canary-sse1
COPY tests/docker/xvfb_roundtrip.py /usr/local/bin/xvfb_roundtrip.py

RUN printf '#!/bin/sh\nexec /usr/bin/qemu-i386-static -cpu "${QEMU_CPU:-athlon,-sse,-sse2}" /usr/local/libexec/gander-video-worker-i586 "$@"\n' \
    > /usr/local/bin/gander-video-worker && chmod +x /usr/local/bin/gander-video-worker

ENV QEMU_CPU=athlon,-sse,-sse2 \
    GST_REGISTRY_FORK=no

CMD ["python3", "/usr/local/bin/xvfb_roundtrip.py"]
