# syntax=docker/dockerfile:1
FROM rust:1.96.0-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY xtask/ xtask/
RUN cargo build --locked --release --package sace-server --bin sace-server

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/sace-dev/sace"
RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates curl git openssl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 sace \
    && useradd --uid 10001 --gid sace --home-dir /var/lib/sace --no-create-home sace \
    && install -d -m 0700 -o sace -g sace /var/lib/sace
COPY --from=build /src/target/release/sace-server /usr/local/bin/sace-server

COPY --chmod=755 packaging/docker-entrypoint.sh /usr/local/bin/sace-entrypoint

ENV HOME=/var/lib/sace
USER 10001:10001
EXPOSE 8443
VOLUME ["/var/lib/sace"]
# This probe stays inside the container and supports the default self-signed certificate.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD curl --fail --silent --show-error --insecure https://127.0.0.1:8443/healthz
ENTRYPOINT ["/usr/local/bin/sace-entrypoint"]
CMD ["serve"]
