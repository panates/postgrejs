#!/usr/bin/env bash
# Runs the driver's test suite through the proxy and the postgrejs_agent worker, as
# `pnpm run test:gateway:extension` does in CI, inside one throwaway Linux container: PostgreSQL 18
# with the extension preloaded and the test database set up as the gateway job sets it up.
#
#   gateway/crates/extension/docker-suite.sh
#   gateway/crates/extension/docker-suite.sh --grep websocket   # mocha arguments
#
# The repository is copied into the container without its node_modules and build output, so
# that pnpm installs Linux packages. The cargo volumes are the ones docker-test.sh uses, and
# postgrejs-gateway-pnpm keeps pnpm's store.
#
# PG_MAJOR=19 runs it on PostgreSQL 19 instead of 18.
set -euo pipefail

pg_major="${PG_MAJOR:-18}"

repo="$(cd "$(dirname "$0")/../../.." && pwd)"

exec docker run --rm \
  -v "$repo":/src:ro \
  -v postgrejs-gateway-cargo:/usr/local/cargo/registry \
  -v postgrejs-gateway-target:/target \
  -v postgrejs-gateway-pnpm:/pnpm-store \
  -e CARGO_TARGET_DIR=/target \
  -e PG_MAJOR="$pg_major" \
  -e PGRX_PG_CONFIG_PATH=/usr/lib/postgresql/"$pg_major"/bin/pg_config \
  rust:1-bookworm bash -euo pipefail -c '
    echo "----- PostgreSQL $PG_MAJOR and Node 22 -----"
    install -d -m 0755 /etc/apt/keyrings
    curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc \
      | gpg --batch --yes --dearmor -o /etc/apt/keyrings/pgdg.gpg
    echo "deb [signed-by=/etc/apt/keyrings/pgdg.gpg] http://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list
    apt-get -qq update
    DEBIAN_FRONTEND=noninteractive apt-get -qq -y install \
      postgresql-$PG_MAJOR postgresql-server-dev-$PG_MAJOR libclang-dev clang rsync xz-utils > /dev/null
    arch=$(dpkg --print-architecture | sed "s/amd64/x64/")
    tarball=$(curl -fsSL https://nodejs.org/dist/latest-v22.x/SHASUMS256.txt \
      | awk -v a="linux-$arch.tar.xz" "\$2 ~ a\"\$\" { print \$2 }")
    curl -fsSL "https://nodejs.org/dist/latest-v22.x/$tarball" | tar -xJ -C /usr/local --strip-components=1
    corepack enable
    node --version

    echo "----- The repository -----"
    rsync -a --exclude node_modules --exclude target --exclude build --exclude .git /src/ /work/
    cd /work
    # support/test-gateway.mjs runs the proxy from gateway/target.
    ln -s /target gateway/target
    pnpm config set store-dir /pnpm-store > /dev/null
    COREPACK_ENABLE_DOWNLOAD_PROMPT=0 pnpm install --frozen-lockfile > /dev/null

    echo "----- The extension -----"
    cargo build --locked --manifest-path gateway/Cargo.toml -p postgrejs-agent-extension \
      --no-default-features --features "pg$PG_MAJOR"
    install -m 0755 /target/debug/libpostgrejs_agent.so \
      "$($PGRX_PG_CONFIG_PATH --pkglibdir)/postgrejs_agent.so"

    echo "----- Configuring -----"
    conf=/etc/postgresql/$PG_MAJOR/main
    cp packages/postgrejs/test/_support/pg_hba.conf $conf/pg_hba.conf
    sed -i "1i host all all ::1/128 oauth issuer=\"https://gateway.test\" scope=\"postgrejs\" validator=postgrejs_agent delegate_ident_mapping=1" \
      $conf/pg_hba.conf
    openssl req -new -x509 -nodes -days 1 -subj "/CN=localhost" \
      -addext "subjectAltName=DNS:localhost" \
      -keyout $conf/server.key -out $conf/server.crt 2> /dev/null
    chown postgres: $conf/server.key $conf/server.crt
    chmod 600 $conf/server.key
    cat >> $conf/postgresql.conf <<EOF
listen_addresses = '"'"'127.0.0.1,::1'"'"'
wal_level = logical
max_prepared_transactions = 100
ssl = on
ssl_cert_file = '"'"'$conf/server.crt'"'"'
ssl_key_file = '"'"'$conf/server.key'"'"'
shared_preload_libraries = '"'"'postgrejs_agent'"'"'
oauth_validator_libraries = '"'"'postgrejs_agent'"'"'
EOF
    pg_ctlcluster $PG_MAJOR main start
    psql() { su postgres -c "psql -q -c \"$1\""; }
    psql "create user postgrejs_test"
    psql "set password_encryption = md5; create user postgrejs_test_md5 with password '"'"'postgrejs_test_md5'"'"'"
    psql "create user postgrejs_test_scram with password '"'"'postgrejs_test_scram'"'"'"
    su postgres -c "createdb -O postgrejs_test postgrejs_test"

    echo "----- The suite -----"
    PGUSER=postgres PGSOCKET=/var/run/postgresql PGDATABASE=postgrejs_test INIT_PG=true \
    LOGIN_MD5=postgrejs_test_md5 LOGIN_SCRAM=postgrejs_test_scram \
    PGGATEWAY_TEST_TOKEN_ROUTE=[::1]:5432 \
      pnpm run test:gateway:extension "$@" \
      || { tail -n 40 /var/log/postgresql/postgresql-$PG_MAJOR-main.log; exit 1; }
    echo "----- The server log -----"
    grep -E "postgrejs.agent" /var/log/postgresql/postgresql-$PG_MAJOR-main.log
  ' docker-suite "$@"
