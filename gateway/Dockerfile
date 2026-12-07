# The container images of postgrejs-gateway and postgrejs-agent: one target each.
#
#   docker buildx build --target gateway --platform linux/amd64,linux/arm64 gateway/
#
# Nothing is compiled here. The images take the static musl binaries the release builds natively
# on x86_64 and arm64 runners, from dist/<arch>/ (amd64 or arm64, as Docker names them), so an
# image runs the same bytes as the archive attached to the release, and arm64 is never built under
# emulation. .github/workflows/gateway-build.yml fills dist/ from the release's own build; to
# build an image by hand, put a binary there from
# `cargo build --release --target <arch>-unknown-linux-musl`.
#
# distroless/static has no shell and no package manager, runs as uid 65532 ("nonroot"), and
# carries the CA bundle that the agent, and the proxy's state and monitor connections, check
# certificates against. A scratch image has none, so the agent could not check a publicly signed
# proxy's certificate there.
#
# The listeners are bound to every address, because 127.0.0.1 inside a container is reachable
# from nowhere else. These are environment variables, and a variable wins over a configuration
# file: to set the address in the file, unset or override the variable as well.

# The version label is written by rman: a release stamps the gateway's version into it, as it does
# into Cargo.toml, so the image built from the release commit carries it.
FROM gcr.io/distroless/static-debian12:nonroot AS base
ARG TARGETARCH
LABEL org.opencontainers.image.source="https://github.com/panates/postgrejs" \
      org.opencontainers.image.licenses="BSD-3-Clause" \
      org.opencontainers.image.version="1.0.0"

FROM base AS agent
LABEL org.opencontainers.image.title="postgrejs-agent" \
      org.opencontainers.image.description="Dials postgrejs-gateway proxies and relays their logins to a PostgreSQL server."
COPY --chmod=0755 dist/${TARGETARCH}/postgrejs-agent /usr/local/bin/postgrejs-agent
ENV PGAGENT_METRICS_LISTEN=0.0.0.0:9091
EXPOSE 9091
ENTRYPOINT ["/usr/local/bin/postgrejs-agent"]

FROM base AS gateway
LABEL org.opencontainers.image.title="postgrejs-gateway" \
      org.opencontainers.image.description="A WebSocket proxy that lets browsers reach PostgreSQL."
COPY --chmod=0755 dist/${TARGETARCH}/postgrejs-gateway /usr/local/bin/postgrejs-gateway
ENV PGGATEWAY_LISTEN=0.0.0.0:8080 \
    PGGATEWAY_METRICS_LISTEN=0.0.0.0:9090
EXPOSE 8080 9090
ENTRYPOINT ["/usr/local/bin/postgrejs-gateway"]
