FROM rust:1-bookworm AS builder

WORKDIR /src

# Download the official esp-emu binary (supports linux/amd64 and linux/arm64)
RUN curl -fsSL https://raw.githubusercontent.com/espressif/esp-emulator/main/install.sh | sh \
    && ESP_EMU_SRC="$(command -v esp-emu || echo "${HOME}/.local/bin/esp-emu")" \
    && if [ "${ESP_EMU_SRC}" != "/usr/local/bin/esp-emu" ]; then cp "${ESP_EMU_SRC}" /usr/local/bin/esp-emu; fi \
    && chmod +x /usr/local/bin/esp-emu \
    && /usr/local/bin/esp-emu --version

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
COPY --from=builder /usr/local/bin/esp-emu /usr/local/bin/esp-emu
COPY boards /app/boards

RUN mkdir -p /workspace
WORKDIR /workspace

ENV MICROEMU_BOARDS_DIR=/app/boards \
    RUST_LOG=info

EXPOSE 8090 8080

ENTRYPOINT ["microemu"]
CMD ["serve", "--transport", "http", "--bind", "0.0.0.0:8090", "--mcp-path", "/mcp", "--uploads-dir", "/tmp/microemu-uploads"]
