#!/usr/bin/env bash
# Runs the gateway's Rust tests on Linux against a PostgreSQL 18 with the validator module
# loaded, all inside one throwaway container. Docker Desktop cannot pass a Unix socket between
# the host and a container, so the module cannot reach an agent on a Mac: the tests run beside
# the server instead.
#
#   gateway/validator/docker-test.sh                 # the whole workspace
#   gateway/validator/docker-test.sh --test validator -p postgrejs-agent
#
# The arguments go to `cargo test`. Two named volumes keep the cargo registry and the build
# between runs; `docker volume rm postgrejs-gateway-cargo postgrejs-gateway-target` drops them.
#
# PG_MAJOR=19 runs it on PostgreSQL 19 instead of 18.
set -euo pipefail

pg_major="${PG_MAJOR:-18}"

gateway="$(cd "$(dirname "$0")/.." && pwd)"

exec docker run --rm \
  -v "$gateway":/src:ro \
  -v postgrejs-gateway-cargo:/usr/local/cargo/registry \
  -v postgrejs-gateway-target:/target \
  -e CARGO_TARGET_DIR=/target \
  -e PG_MAJOR="$pg_major" \
  rust:1-bookworm bash -euo pipefail -c '
    echo "----- PostgreSQL $PG_MAJOR -----"
    install -d -m 0755 /etc/apt/keyrings
    curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc \
      | gpg --batch --yes --dearmor -o /etc/apt/keyrings/pgdg.gpg
    echo "deb [signed-by=/etc/apt/keyrings/pgdg.gpg] http://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list
    apt-get -qq update
    DEBIAN_FRONTEND=noninteractive apt-get -qq -y install postgresql-$PG_MAJOR postgresql-server-dev-$PG_MAJOR libssl-dev libkrb5-dev > /dev/null

    echo "----- The validator module -----"
    cp -r /src/validator /tmp/validator
    make -s -C /tmp/validator PG_CONFIG=/usr/lib/postgresql/$PG_MAJOR/bin/pg_config COPT=-Werror install

    echo "----- Configuring -----"
    conf=/etc/postgresql/$PG_MAJOR/main
    socket=/run/postgrejs-gateway/validator.sock
    install -d -m 0755 /run/postgrejs-gateway
    cat >> $conf/postgresql.conf <<EOF
listen_addresses = '"'"'127.0.0.1,::1'"'"'
oauth_validator_libraries = '"'"'postgrejs_gateway'"'"'
postgrejs_gateway.agent_socket = '"'"'$socket'"'"'
postgrejs_gateway.agent_uid = $(id -u)
EOF
    cat > $conf/pg_hba.conf <<EOF
local all all trust
host  all all ::1/128      oauth issuer="https://gateway.test" scope="postgrejs" validator=postgrejs_gateway delegate_ident_mapping=1
host  all all 127.0.0.1/32 trust
EOF
    pg_ctlcluster $PG_MAJOR main start

    echo "----- cargo test -----"
    cd /src
    PGGATEWAY_TEST_PG=127.0.0.1:5432 \
    PGGATEWAY_TEST_SOCKET=/var/run/postgresql \
    PGGATEWAY_TEST_TOKEN_ROUTE=[::1]:5432 \
    PGGATEWAY_TEST_VALIDATOR_SOCKET=$socket \
    PGGATEWAY_TEST_VALIDATOR_UID=$(id -u postgres) \
    PGGATEWAY_TEST_VALIDATOR_GROUP=$(id -g postgres) \
      cargo test --locked "$@" || { tail -n 30 /var/log/postgresql/postgresql-$PG_MAJOR-main.log; exit 1; }
  ' docker-test "$@"
