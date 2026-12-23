FROM rust:1-bookworm AS builder

WORKDIR /src

# Copy workspace manifests, protobuf definitions, and crate sources
COPY Cargo.toml Cargo.lock ./
COPY proto ./proto
COPY crates ./crates

# Build the microemu release binary
RUN cargo build --release --bin microemu \
    && cp /src/target/release/microemu /usr/local/bin/microemu

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/microemu /usr/local/bin/microemu
COPY boards /app/boards

RUN mkdir -p /workspace
WORKDIR /workspace

ENV MICROEMU_BOARDS_DIR=/app/boards \
    RUST_LOG=info

EXPOSE 8090 8080

ENTRYPOINT ["microemu"]
CMD ["serve", "--bind", "0.0.0.0:8090"]
