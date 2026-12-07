# ==============================================================================
# Stage 1: Multi-Target Rust Builder (cmk-noc + static musl cmk_excel_exporter)
# ==============================================================================
FROM rust:bookworm AS builder
ARG EXPORTER_TARGET=x86_64-unknown-linux-musl

RUN apt-get update && apt-get install -y --no-install-recommends \
    musl-tools \
    pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add "${EXPORTER_TARGET}"

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

# 1. Build NOC Command Center server (release, LTO, stripped, locked)
RUN cargo build --release --locked -p cmk-noc

# 2. Build 100% static musl Checkmk CGI Excel/RRD Exporter (runs in any Checkmk distro)
RUN cargo build --release --locked -p cmk-exporter --target "${EXPORTER_TARGET}"

# ==============================================================================
# Stage 2: Minimal Non-Root Production Runtime (<25 MB RAM footprint)
# ==============================================================================
FROM debian:bookworm-slim AS runtime
ARG EXPORTER_TARGET=x86_64-unknown-linux-musl

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 cmknoc \
    && useradd --system --uid 10001 --gid cmknoc --create-home cmknoc \
    && mkdir -p /app/data /opt/cmk-addon \
    && chown -R cmknoc:cmknoc /app

WORKDIR /app

# Main NOC binary
COPY --from=builder /build/target/release/cmk-noc /usr/local/bin/cmk-noc

# Pre-compiled Checkmk OMD Add-on bundle ready for `docker cp` into `checkmk` container
COPY --from=builder /build/target/${EXPORTER_TARGET}/release/cmk_excel_exporter /opt/cmk-addon/cmk_excel_exporter
COPY checkmk-addon/cmk_addon_menu.py /opt/cmk-addon/cmk_addon_menu.py
COPY checkmk-addon/install_cmk_rust.sh /opt/cmk-addon/install_cmk_rust.sh
RUN chmod 755 /usr/local/bin/cmk-noc /opt/cmk-addon/cmk_excel_exporter /opt/cmk-addon/install_cmk_rust.sh \
    && printf '#!/bin/sh\nset -e\nmkdir -p "${NOC_DATA_DIR:-/app/data}"\nchown -R cmknoc:cmknoc "${NOC_DATA_DIR:-/app/data}"\nexec chroot --userspec=10001:10001 / /usr/local/bin/cmk-noc\n' > /usr/local/bin/docker-entrypoint.sh \
    && chmod 755 /usr/local/bin/docker-entrypoint.sh

ENV HOST=0.0.0.0
ENV PORT=3010
ENV NOC_DATA_DIR=/app/data
ENV RUST_LOG=cmk_noc=info

EXPOSE 3010

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:3010/api/healthz"]

CMD ["/usr/local/bin/docker-entrypoint.sh"]
