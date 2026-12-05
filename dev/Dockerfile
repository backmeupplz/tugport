# Linux build + test box: Rust (glibc + static musl), its own Docker daemon, git, WireGuard tools.
FROM rust:1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85
RUN apt-get update && apt-get install -y --no-install-recommends \
      musl-tools git iptables iproute2 wireguard-tools procps curl ca-certificates jq sqlite3 dnsutils \
    && curl -fsSL https://get.docker.com | sh \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add "$(uname -m)-unknown-linux-musl" && rustup component add clippy rustfmt
COPY start.sh /usr/local/bin/start-dev
ENTRYPOINT ["/usr/local/bin/start-dev"]
