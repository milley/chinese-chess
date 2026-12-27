# === Stage 1: Build Rust backend ===
FROM rust:1.85-slim-bookworm AS builder-rust

RUN apt-get update && apt-get install -y pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Dependency caching: copy manifests first, create dummy sources
COPY Cargo.toml Cargo.lock ./
COPY chess-engine/Cargo.toml chess-engine/Cargo.toml
COPY chess-server/Cargo.toml chess-server/Cargo.toml
RUN mkdir -p chess-engine/src && echo "" > chess-engine/src/lib.rs
RUN mkdir -p chess-server/src && echo "fn main() {}" > chess-server/src/main.rs
RUN cargo build --release --bin chess-server 2>/dev/null || true

# Copy real source and rebuild (only app code recompiles, deps are cached)
COPY chess-engine/ chess-engine/
COPY chess-server/ chess-server/
RUN touch chess-engine/src/lib.rs chess-server/src/main.rs
RUN cargo build --release --bin chess-server

# === Stage 2: Build Vue frontend ===
FROM node:22-alpine AS builder-client

WORKDIR /app
COPY chess-client/package.json chess-client/package-lock.json* ./
RUN npm ci
COPY chess-client/ .
RUN npm run build

# === Stage 3: Runtime ===
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y curl ca-certificates && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder-rust /app/target/release/chess-server .
COPY --from=builder-client /app/dist ./dist

EXPOSE 3000
CMD ["./chess-server"]
