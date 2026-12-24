# The preci org server. The build context is the repo root, and .dockerignore says what goes in:
#   docker compose -f deploy/docker-compose.yml up

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p preci-server \
    && cp target/release/preci-server /usr/local/bin/preci-server

FROM debian:bookworm-slim
# ca-certificates: TLS to GitHub and the SSO provider. curl: the health check.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 preci \
    && useradd --system --uid 10001 --gid preci --home-dir /data --shell /usr/sbin/nologin preci \
    && install --directory --owner preci --group preci --mode 0700 /data
COPY --from=build /usr/local/bin/preci-server /usr/local/bin/preci-server
# A number, so tools can tell this isn't root.
USER 10001:10001
ENV PRECI_DATA=/data PRECI_LISTEN=0.0.0.0:8787
VOLUME /data
EXPOSE 8787
HEALTHCHECK --interval=5s --timeout=5s --start-period=60s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8787/healthz || exit 1
ENTRYPOINT ["preci-server"]
