FROM node:24-trixie-slim AS node

FROM rust:1-trixie AS build
WORKDIR /src
COPY --from=node /usr/local/ /usr/local/
COPY web/package.json web/package-lock.json ./web/
RUN --mount=type=cache,target=/root/.npm \
    npm ci --prefix web --ignore-scripts --no-audit --no-fund

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY web ./web
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked --bin quiet-sync \
    && install -m 0755 target/release/quiet-sync /usr/local/bin/quiet-sync

FROM debian:trixie-slim
LABEL org.opencontainers.image.source="https://github.com/jjl9807/quiet-sync" \
      org.opencontainers.image.licenses="MIT"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 quiet-sync \
    && useradd --uid 10001 --gid quiet-sync --home-dir /var/lib/quiet-sync --no-create-home --shell /usr/sbin/nologin quiet-sync \
    && install -d -o quiet-sync -g quiet-sync -m 0700 /var/lib/quiet-sync

WORKDIR /etc/quiet-sync
COPY LICENSE /usr/share/doc/quiet-sync/LICENSE
COPY deploy/docker/config.toml ./
COPY --from=build /usr/local/bin/quiet-sync /usr/local/bin/quiet-sync
ENV QUIET_SYNC_PUBLIC_URL=http://127.0.0.1:8080
USER 10001:10001
VOLUME ["/var/lib/quiet-sync"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["curl", "--fail", "--silent", "--show-error", "--noproxy", "*", "--max-time", "4", "http://127.0.0.1:8080/ready"]
ENTRYPOINT ["quiet-sync"]
CMD ["serve"]
