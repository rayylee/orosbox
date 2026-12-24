#!/usr/bin/env bash
# Starts the installed PostgreSQL cluster (Debian/Ubuntu packaging) and makes
# sure the orosbox role and database exist. Version-agnostic: the cluster is
# discovered with pg_lsclusters instead of hardcoding a major version, so it
# works on any host or CI image. The e2e scripts call this as root.
set -euo pipefail

PGHOST="${PGHOST:-127.0.0.1}"

if ! pg_isready -h "$PGHOST" -p 5432 >/dev/null 2>&1; then
  # pg_lsclusters columns: version port status owner datadir logfile
  CLUSTER="$(pg_lsclusters --no-header | awk '$3 != "online" {print $1, $2; exit}')"
  [ -n "$CLUSTER" ] || CLUSTER="$(pg_lsclusters --no-header | awk '{print $1, $2; exit}')"
  if [ -z "$CLUSTER" ]; then
    echo "no PostgreSQL cluster found; install the 'postgresql' package" >&2
    exit 1
  fi
  # shellcheck disable=SC2086
  pg_ctlcluster $CLUSTER start || true
fi

for _ in $(seq 1 50); do
  pg_isready -h "$PGHOST" -p 5432 >/dev/null 2>&1 && break
  sleep 0.2
done
pg_isready -h "$PGHOST" -p 5432

if ! su postgres -c "psql -tAc \"SELECT 1 FROM pg_roles WHERE rolname='orosbox'\"" | grep -q 1; then
  su postgres -c "psql -c \"CREATE USER orosbox WITH PASSWORD 'orosbox';\""
fi
if ! su postgres -c "psql -tAc \"SELECT 1 FROM pg_database WHERE datname='orosbox'\"" | grep -q 1; then
  su postgres -c "createdb -O orosbox orosbox"
fi
