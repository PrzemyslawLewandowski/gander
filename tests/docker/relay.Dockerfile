FROM rust:1-slim-bookworm AS builder

RUN cargo install --locked --root /usr/local iroh-relay --version 1.7.0 --features server

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/iroh-relay /usr/local/bin/iroh-relay

EXPOSE 3340
CMD ["iroh-relay", "--dev"]
