#!/usr/bin/env bash
# Runs the driver's test suite through the proxy and a real agent with token logins, as
# `pnpm run test:gateway:access` and `test:gateway:token` do in CI, inside one throwaway Linux
# container: PostgreSQL 18 with this validator module loaded and the test database set up as the
# gateway job sets it up. Neither mode runs on a Mac, where Docker Desktop cannot pass the
# module's Unix socket between the host and a container.
#
#   gateway/validator/docker-suite.sh                      # test:gateway:access
#   gateway/validator/docker-suite.sh token                # test:gateway:token
#   gateway/validator/docker-suite.sh access --grep pool   # mocha arguments after the mode
#
# The repository is copied into the container without its node_modules and build output, so
# that pnpm installs Linux packages. The volumes are the ones crates/extension/docker-suite.sh
# uses.
#
# PG_MAJOR=19 runs it on PostgreSQL 19 instead of 18.
set -euo pipefail

pg_major="${PG_MAJOR:-18}"

mode=access
case "${1:-}" in
  access | token)
    mode=$1
    shift
    ;;
esac

repo="$(cd "$(dirname "$0")/../.." && pwd)"

exec docker run --rm \
  -v "$repo":/src:ro \
  -v postgrejs-gateway-cargo:/usr/local/cargo/registry \
  -v postgrejs-gateway-target:/target \
  -v postgrejs-gateway-pnpm:/pnpm-store \
  -e CARGO_TARGET_DIR=/target \
  -e PG_MAJOR="$pg_major" \
  -e MODE="$mode" \
  rust:1-bookworm bash -euo pipefail -c '
    echo "----- PostgreSQL $PG_MAJOR and Node 22 -----"
    install -d -m 0755 /etc/apt/keyrings
    curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc \
      | gpg --batch --yes --dearmor -o /etc/apt/keyrings/pgdg.gpg
    echo "deb [signed-by=/etc/apt/keyrings/pgdg.gpg] http://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list
    apt-get -qq update
    DEBIAN_FRONTEND=noninteractive apt-get -qq -y install \
      postgresql-$PG_MAJOR postgresql-server-dev-$PG_MAJOR libssl-dev libkrb5-dev rsync xz-utils > /dev/null
    arch=$(dpkg --print-architecture | sed "s/amd64/x64/")
    tarball=$(curl -fsSL https://nodejs.org/dist/latest-v22.x/SHASUMS256.txt \
      | awk -v a="linux-$arch.tar.xz" "\$2 ~ a\"\$\" { print \$2 }")
    curl -fsSL "https://nodejs.org/dist/latest-v22.x/$tarball" | tar -xJ -C /usr/local --strip-components=1
    corepack enable
    node --version

    echo "----- The repository -----"
    rsync -a --exclude node_modules --exclude target --exclude build --exclude .git /src/ /work/
    cd /work
    # support/test-gateway.mjs runs the proxy and the agent from gateway/target.
    ln -s /target gateway/target
    pnpm config set store-dir /pnpm-store > /dev/null
    COREPACK_ENABLE_DOWNLOAD_PROMPT=0 pnpm install --frozen-lockfile > /dev/null

    echo "----- The validator module -----"
    make -s -C gateway/validator PG_CONFIG=/usr/lib/postgresql/$PG_MAJOR/bin/pg_config COPT=-Werror install

    echo "----- Configuring -----"
    conf=/etc/postgresql/$PG_MAJOR/main
    socket=/run/postgrejs-gateway/validator.sock
    install -d -m 0755 /run/postgrejs-gateway
    cp packages/postgrejs/test/_support/pg_hba.conf $conf/pg_hba.conf
    # pg_hba.conf matches the client address, so the token route is ::1 and the suite 127.0.0.1.
    sed -i "1i host all all ::1/128 oauth issuer=\"https://gateway.test\" scope=\"postgrejs\" validator=postgrejs_gateway delegate_ident_mapping=1" \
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
oauth_validator_libraries = '"'"'postgrejs_gateway'"'"'
postgrejs_gateway.agent_socket = '"'"'$socket'"'"'
postgrejs_gateway.agent_uid = $(id -u)
EOF
    pg_ctlcluster $PG_MAJOR main start
    psql() { su postgres -c "psql -q -c \"$1\""; }
    psql "create user postgrejs_test"
    psql "set password_encryption = md5; create user postgrejs_test_md5 with password '"'"'postgrejs_test_md5'"'"'"
    psql "create user postgrejs_test_scram with password '"'"'postgrejs_test_scram'"'"'"
    su postgres -c "createdb -O postgrejs_test postgrejs_test"

    echo "----- The suite: test:gateway:$MODE -----"
    PGUSER=postgres PGSOCKET=/var/run/postgresql PGDATABASE=postgrejs_test INIT_PG=true \
    LOGIN_MD5=postgrejs_test_md5 LOGIN_SCRAM=postgrejs_test_scram \
    PGGATEWAY_TEST_TOKEN_ROUTE=[::1]:5432 \
    PGGATEWAY_TEST_VALIDATOR_SOCKET=$socket \
    PGGATEWAY_TEST_VALIDATOR_UID=$(id -u postgres) \
    PGGATEWAY_TEST_VALIDATOR_GROUP=$(id -g postgres) \
      pnpm run "test:gateway:$MODE" "$@" \
      || { tail -n 40 /var/log/postgresql/postgresql-$PG_MAJOR-main.log; exit 1; }
  ' docker-suite "$@"
