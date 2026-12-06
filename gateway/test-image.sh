#!/usr/bin/env bash
# Builds the gateway and agent images from the binaries in dist/<arch>/ (see Dockerfile) for this
# machine's architecture, runs each, and checks what a container platform relies on: the binary
# runs at all (it is static, and distroless has no libc), it runs as nonroot, its listeners are
# reachable from outside the container, the health checks answer, and the CA bundle is there.
#
#   gateway/test-image.sh            # from anywhere; needs Docker with buildx and curl
#
# CI runs it in the "Gateway images and installer" job of test.yml; the release builds the same
# Dockerfile.
set -euo pipefail

cd "$(dirname "$0")"
tag=postgrejs-test-$$
containers=()
cleanup() {
  for c in "${containers[@]}"; do docker rm -f "$c" >/dev/null 2>&1 || true; done
  docker image rm -f "$tag-gateway" "$tag-agent" >/dev/null 2>&1 || true
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  for c in "${containers[@]}"; do docker logs "$c" >&2 || true; done
  exit 1
}

# `status url` prints the HTTP status and the body, on one line.
status() { curl -s -o /dev/stdout -w ' %{http_code}' "$1" | tr '\n' ' '; }

# `wait_for url` waits up to 10 seconds for anything to answer at url.
wait_for() {
  for _ in $(seq 100); do
    curl -s -o /dev/null "$1" && return 0
    sleep 0.1
  done
  fail "nothing answers at $1"
}

for target in gateway agent; do
  docker buildx build --quiet --load --target "$target" --build-arg VERSION=test \
    --tag "$tag-$target" . >/dev/null
done

# The user is distroless' nonroot, never root.
for target in gateway agent; do
  user=$(docker image inspect --format '{{.Config.User}}' "$tag-$target")
  [ "$user" = "65532" ] || fail "$target runs as '$user', not 65532"
done

# The binary runs in an image with no libc, and reports the version it was built as.
version=$(docker run --rm "$tag-gateway" --version)
case "$version" in postgrejs-gateway\ *) ;; *) fail "gateway --version: $version" ;; esac
version=$(docker run --rm "$tag-agent" --version)
case "$version" in postgrejs-agent\ *) ;; *) fail "agent --version: $version" ;; esac

# The proxy listens on every address, so a published port reaches it, and so do the health checks.
gateway=$(docker run -d -p 127.0.0.1::8080 -p 127.0.0.1::9090 "$tag-gateway" --upstream 127.0.0.1:1)
containers+=("$gateway")
relay=$(docker port "$gateway" 8080/tcp | head -1)
metrics=$(docker port "$gateway" 9090/tcp | head -1)
wait_for "http://$metrics/healthz"
[ "$(status "http://$metrics/healthz")" = "ok  200" ] || fail "gateway /healthz: $(status "http://$metrics/healthz")"
[ "$(status "http://$metrics/readyz")" = "ready  200" ] || fail "gateway /readyz: $(status "http://$metrics/readyz")"
curl -s "http://$metrics/metrics" | grep -q '^postgrejs_gateway_connections 0$' \
  || fail "gateway /metrics has no connections gauge"
# A plain GET is not a WebSocket upgrade; any HTTP answer shows the relay port is reachable.
code=$(curl -s -o /dev/null -w '%{http_code}' "http://$relay/")
[ "$code" != "000" ] || fail "nothing answers on the relay port $relay"

# The agent is alive but not ready without a tunnel, and says why.
agent=$(docker run -d -p 127.0.0.1::9091 \
  -e PGAGENT_KEY=pgak_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \
  "$tag-agent" --gateway ws://127.0.0.1:1 --backend-address 127.0.0.1:1 \
  --database postgres --monitor-url postgres://monitor@127.0.0.1:1/postgres)
containers+=("$agent")
agent_metrics=$(docker port "$agent" 9091/tcp | head -1)
wait_for "http://$agent_metrics/healthz"
[ "$(status "http://$agent_metrics/readyz")" = "no tunnel to a proxy is open  503" ] \
  || fail "agent /readyz: $(status "http://$agent_metrics/readyz")"

# The CA bundle the agent checks a proxy's certificate against (rustls-native-certs reads it).
bundle=$(docker create "$tag-agent")
containers+=("$bundle")
certs=$(docker cp "$bundle:/etc/ssl/certs/ca-certificates.crt" - | tar -xO | grep -c 'BEGIN CERTIFICATE' || true)
[ "$certs" -gt 100 ] || fail "the image holds $certs CA certificates"

echo "ok: gateway and agent images ($(uname -m)), $certs CA certificates"
