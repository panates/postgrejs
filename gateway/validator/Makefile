# The OAuth validator module for PostgreSQL 18 and 19. Built with PGXS against the server it is
# installed into:
#
#   make PG_CONFIG=/path/to/pg_config
#   sudo make install PG_CONFIG=/path/to/pg_config
#
# Besides the server's headers (postgresql-server-dev-18 or -19 on Debian and Ubuntu), it needs those
# of OpenSSL and Kerberos, which libpq-be.h includes: libssl-dev and libkrb5-dev.

MODULES = postgrejs_gateway
PGFILEDESC = "postgrejs_gateway - OAuth validator for postgrejs-gateway token logins"

PG_CONFIG ?= pg_config
PGXS := $(shell $(PG_CONFIG) --pgxs)
include $(PGXS)
