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

# Keep the original binary available for debugging and strip only the runtime copy.
RUN install -D -m 0644 "$(gcc -print-file-name=libgcc_s.so.1)" /out/libgcc_s.so.1 \
    && strip --strip-unneeded -o /out/quiet-sync /usr/local/bin/quiet-sync

FROM scratch AS unstripped
COPY --from=build /usr/local/bin/quiet-sync /quiet-sync

# Release builds supply these files with --build-context runtime-files=... and skip compilation.
FROM scratch AS runtime-files
COPY --from=build /etc/ssl/certs/ca-certificates.crt /
COPY --from=build /out/ /

FROM busybox:1.37-glibc
LABEL org.opencontainers.image.source="https://github.com/jjl9807/quiet-sync" \
      org.opencontainers.image.licenses="MIT"
RUN addgroup -g 10001 quiet-sync \
    && adduser -D -H -u 10001 -G quiet-sync -h /var/lib/quiet-sync -s /bin/false quiet-sync \
    && install -d -o quiet-sync -g quiet-sync -m 0700 /var/lib/quiet-sync

WORKDIR /etc/quiet-sync
COPY LICENSE /usr/share/doc/quiet-sync/LICENSE
COPY deploy/docker/config.toml ./
COPY --from=runtime-files /ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=runtime-files /libgcc_s.so.1 /lib/libgcc_s.so.1
COPY --from=runtime-files /quiet-sync /usr/local/bin/quiet-sync
ENV QUIET_SYNC_PUBLIC_URL=http://127.0.0.1:8080
USER 10001:10001
RUN quiet-sync check-config
VOLUME ["/var/lib/quiet-sync"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["wget", "-q", "-Y", "off", "-T", "4", "-O", "/dev/null", "http://127.0.0.1:8080/ready"]
ENTRYPOINT ["quiet-sync"]
CMD ["serve"]
