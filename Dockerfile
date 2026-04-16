# Multi-stage build: compile once, ship a slim runtime image.
#
# The container needs `gmgn-cli` (npm) available at runtime since SmartSniffer
# shells out to it. We install Node + the GMGN CLI in the runtime stage.

FROM rust:1.82-slim AS builder
WORKDIR /build

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# Prime the dependency cache with a dummy main.rs — this layer is only
# invalidated when Cargo.toml / Cargo.lock change, not on src edits.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
 && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/deps/smartsniffer* target/release/smartsniffer*

# Now build the real sources on top of the cached deps.
COPY src ./src
RUN cargo build --release --locked --frozen \
 && strip target/release/smartsniffer

FROM debian:bookworm-slim AS runtime
WORKDIR /app

# Node 20 + gmgn-cli + tini for PID 1.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates tini curl gnupg \
 && curl -fsSL https://deb.nodesource.com/setup_20.x | bash - \
 && apt-get install -y --no-install-recommends nodejs \
 && npm install -g gmgn-cli \
 && apt-get purge -y curl gnupg \
 && apt-get autoremove -y \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/smartsniffer /usr/local/bin/smartsniffer
COPY config.toml.example /app/config.toml.example

RUN useradd --create-home --shell /bin/bash sniffer \
 && chown -R sniffer:sniffer /app
USER sniffer

# Metrics port (0 = disabled).
EXPOSE 9898

# GMGN credentials are expected at /home/sniffer/.config/gmgn/.env — mount a
# volume or pass via docker secrets.
ENV RUST_LOG=smartsniffer=info

ENTRYPOINT ["/usr/bin/tini", "--", "smartsniffer"]
CMD ["--config", "/app/config.toml", "run"]
