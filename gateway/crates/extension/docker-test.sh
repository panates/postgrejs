#!/usr/bin/env bash
# Builds the extension, preloads it into a PostgreSQL 18 and runs its tests, all inside one
# throwaway Linux container. pgrx builds against the server's own headers, and the worker dials a
# proxy in the test's process at 127.0.0.1, so the tests run beside the server. ::1 is the token
# route, which pg_hba.conf sends to the extension's own validator, except for the database
# postgrejs_full, which it rejects there. The table holds 16 tickets, so that a test can fill it
# with logins to that database. A second server, on port 5433, loads the library as its validator
# alone. The role postgrejs_scram logs in over 127.0.0.1 with a SCRAM password, over TLS with
# Debian's own certificate, for the test that binds SCRAM to it.
#
#   gateway/crates/extension/docker-test.sh
#   gateway/crates/extension/docker-test.sh registers   # only the tests whose names match
#
# The arguments go to the test binary, after `--`. The named volumes are the ones
# gateway/validator/docker-test.sh uses: `docker volume rm postgrejs-gateway-cargo
# postgrejs-gateway-target` drops them.
#
# PG_MAJOR=19 runs it on PostgreSQL 19 instead of 18.
set -euo pipefail

pg_major="${PG_MAJOR:-18}"

gateway="$(cd "$(dirname "$0")/../.." && pwd)"

exec docker run --rm \
  -v "$gateway":/src:ro \
  -v postgrejs-gateway-cargo:/usr/local/cargo/registry \
  -v postgrejs-gateway-target:/target \
  -e CARGO_TARGET_DIR=/target \
  -e PG_MAJOR="$pg_major" \
  -e PGRX_PG_CONFIG_PATH=/usr/lib/postgresql/"$pg_major"/bin/pg_config \
  rust:1-bookworm bash -euo pipefail -c '
    echo "----- PostgreSQL $PG_MAJOR -----"
    install -d -m 0755 /etc/apt/keyrings
    curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc \
      | gpg --batch --yes --dearmor -o /etc/apt/keyrings/pgdg.gpg
    echo "deb [signed-by=/etc/apt/keyrings/pgdg.gpg] http://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list
    apt-get -qq update
    DEBIAN_FRONTEND=noninteractive apt-get -qq -y install \
      postgresql-$PG_MAJOR postgresql-server-dev-$PG_MAJOR libclang-dev clang > /dev/null

    echo "----- The extension -----"
    cd /src
    cargo build --locked -p postgrejs-agent-extension \
      --no-default-features --features "pg$PG_MAJOR"
    install -m 0755 /target/debug/libpostgrejs_agent.so \
      "$($PGRX_PG_CONFIG_PATH --pkglibdir)/postgrejs_agent.so"

    echo "----- Configuring -----"
    conf=/etc/postgresql/$PG_MAJOR/main
    cat >> $conf/postgresql.conf <<EOF
listen_addresses = '"'"'127.0.0.1,::1'"'"'
shared_preload_libraries = '"'"'postgrejs_agent'"'"'
oauth_validator_libraries = '"'"'postgrejs_agent'"'"'
postgrejs_agent.max_tickets = 16
ssl = on
EOF
    cat > $conf/pg_hba.conf <<EOF
local all all trust
host  postgrejs_full all ::1/128 reject
host  all all ::1/128      oauth issuer="https://gateway.test" scope="postgrejs" validator=postgrejs_agent delegate_ident_mapping=1
host  all postgrejs_scram 127.0.0.1/32 scram-sha-256
host  all all 127.0.0.1/32 trust
EOF
    pg_ctlcluster $PG_MAJOR main start
    pg_createcluster $PG_MAJOR unloaded -p 5433 > /dev/null
    cat >> /etc/postgresql/$PG_MAJOR/unloaded/postgresql.conf <<EOF
listen_addresses = '"'"'127.0.0.1,::1'"'"'
oauth_validator_libraries = '"'"'postgrejs_agent'"'"'
logging_collector = on
EOF
    cp $conf/pg_hba.conf /etc/postgresql/$PG_MAJOR/unloaded/pg_hba.conf
    pg_ctlcluster $PG_MAJOR unloaded start

    echo "----- cargo test -----"
    PGGATEWAY_TEST_PG=127.0.0.1:5432 PGGATEWAY_TEST_EXTENSION=1 PGGATEWAY_TEST_TOKEN_ROUTE=[::1]:5432 \
    PGGATEWAY_TEST_UNLOADED_PG=127.0.0.1:5433 PGGATEWAY_TEST_UNLOADED_ROUTE=[::1]:5433 \
    PGGATEWAY_TEST_REJECTED_DATABASE=postgrejs_full \
      cargo test --locked -p postgrejs-agent --test extension -- "$@" \
      || { tail -n 40 /var/log/postgresql/postgresql-$PG_MAJOR-main.log; exit 1; }
    PGGATEWAY_TEST_PG=127.0.0.1:5432 PGGATEWAY_TEST_SCRAM_ROLE=postgrejs_scram \
      cargo test --locked -p postgrejs-gateway-core --test pg_tls
    echo "----- The server log -----"
    grep -E "postgrejs.agent" /var/log/postgresql/postgresql-$PG_MAJOR-main.log
  ' docker-test "$@"
