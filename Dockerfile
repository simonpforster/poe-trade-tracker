# syntax=docker/dockerfile:1

# ---- Dependencies --------------------------------------------------------
FROM rust:1.100.1-bookworm AS deps
WORKDIR /src
# aws-lc-sys (rustls) builds with cmake.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake \
 && rm -rf /var/lib/apt/lists/*
# The toolchain file decides the compiler; the base image only saves a download.
COPY rust-toolchain.toml ./
# aws-lc-sys (rustls, through reqwest) builds with cmake.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake \
 && rm -rf /var/lib/apt/lists/* \
 && rustup toolchain install
COPY Cargo.toml Cargo.lock ./
COPY crates/domain/Cargo.toml crates/domain/
COPY crates/application/Cargo.toml crates/application/
COPY crates/adapter/Cargo.toml crates/adapter/
# Stub sources, so this layer only depends on the manifests. The stubs' own
# output is removed: cargo would otherwise take it for up to date when the real
# sources have older timestamps.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    mkdir crates/domain/src crates/application/src crates/adapter/src \
 && touch crates/domain/src/lib.rs crates/application/src/lib.rs crates/adapter/src/lib.rs \
 && echo 'fn main() {}' > crates/adapter/src/main.rs \
 && cargo build --release --locked --bin poe-trade-tracker \
 && cargo clean --release --locked -p poe-trade-tracker-domain -p poe-trade-tracker-application -p poe-trade-tracker-adapter \
 && rm -r crates/*/src

# ---- Build ---------------------------------------------------------------
FROM deps AS build
# Templates and migrations are compiled into the binary.
COPY crates crates
COPY templates templates
COPY migrations migrations
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release --locked --bin poe-trade-tracker \
 && cp target/release/poe-trade-tracker /poe-trade-tracker \
 && mkdir /data

# ---- Run -----------------------------------------------------------------
# glibc, CA certificates and a non-root user, nothing else.
# Pinned by digest so Dependabot can propose rebuilt images; the tag never changes.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
WORKDIR /app
COPY --from=build /poe-trade-tracker /app/poe-trade-tracker
# Owned by the nonroot user so a fresh named volume mounted here is writable.
COPY --from=build --chown=nonroot:nonroot /data /app/data
ENV HOST=0.0.0.0 \
    PORT=8080 \
    DATABASE_PATH=/app/data/poe-trade-tracker.db \
    RUST_LOG=info
EXPOSE 8080
VOLUME ["/app/data"]
ENTRYPOINT ["/app/poe-trade-tracker"]
