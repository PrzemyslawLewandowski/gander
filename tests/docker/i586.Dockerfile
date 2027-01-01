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
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add i586-unknown-linux-gnu

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/core ./crates/core
COPY crates/tui ./crates/tui
# Minimal placeholder for video-worker member so workspace manifest resolves without GStreamer libs.
RUN mkdir -p crates/video-worker/src && \
    printf '[package]\nname = "gander-video-worker"\nversion = "0.1.0"\nedition = "2024"\n[features]\ndefault = ["crypto-ring"]\ncrypto-ring = []\ncrypto-openssl = []\n[dependencies]\n' > crates/video-worker/Cargo.toml && \
    printf 'fn main() {}\n' > crates/video-worker/src/main.rs

ENV CC_i586_unknown_linux_gnu=i686-linux-gnu-gcc \
    AR_i586_unknown_linux_gnu=i686-linux-gnu-ar \
    CARGO_TARGET_I586_UNKNOWN_LINUX_GNU_LINKER=i686-linux-gnu-gcc \
    PKG_CONFIG_ALLOW_CROSS=1 \
    PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig

RUN cargo build --release --target i586-unknown-linux-gnu \
    -p gander-tui --no-default-features --features crypto-openssl

# Negative SIGILL canary binaries to verify QEMU enforces the target CPU's SSE/SSE2 limits.
RUN mkdir -p /out && \
    printf 'int main(void) { __asm__ __volatile__(".byte 0x66, 0x0f, 0x57, 0xc0"); return 0; }\n' > /tmp/canary-sse2.c && \
    printf 'int main(void) { __asm__ __volatile__(".byte 0x0f, 0x57, 0xc0"); return 0; }\n' > /tmp/canary-sse1.c && \
    i686-linux-gnu-gcc -march=i586 -mno-sse -mno-sse2 -O0 /tmp/canary-sse2.c -o /out/canary-sse2 && \
    i686-linux-gnu-gcc -march=i586 -mno-sse -mno-sse2 -O0 /tmp/canary-sse1.c -o /out/canary-sse1

FROM --platform=linux/386 i386/debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    iproute2 \
    iptables \
    iputils-ping \
    libssl3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=qemu /usr/bin/qemu-i386-static /usr/bin/qemu-i386-static
COPY --from=builder /src/target/i586-unknown-linux-gnu/release/gander /usr/local/libexec/gander-i586
COPY --from=builder /out/canary-sse2 /usr/local/libexec/canary-sse2
COPY --from=builder /out/canary-sse1 /usr/local/libexec/canary-sse1

RUN printf '#!/bin/sh\nexec /usr/bin/qemu-i386-static -cpu "${QEMU_CPU:-athlon,-sse,-sse2}" /usr/local/libexec/gander-i586 "$@"\n' \
    > /usr/local/bin/gander && chmod +x /usr/local/bin/gander

# Default to athlon,-sse,-sse2 because QEMU 7.2's translator lets `xorpd` through on
# `-cpu pentium3` / `-cpu athlon` unless SSE is explicitly disabled.
ENV QEMU_CPU=athlon,-sse,-sse2 \
    HOME=/root \
    XDG_CONFIG_HOME=/root/.config \
    XDG_DATA_HOME=/root/.local/share

CMD ["sleep", "infinity"]
