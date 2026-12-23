#!/usr/bin/env bash
# Postgres on the database machine (as root).
#   postgres.sh install            install it, with its data on /data, and restore the prepared database
#   postgres.sh reset prepared     put the prepared database back
#   postgres.sh reset empty        an empty database
set -euo pipefail
dir=/opt/refhir-bench
version=${PG_VERSION:-17}

sql() { (cd / && runuser -u postgres -- psql -v ON_ERROR_STOP=1 -qAt "$@"); }

case "$1" in
  install)
    if [ ! -d "/usr/lib/postgresql/$version" ]; then
      apt-get install -y -q postgresql-common > /dev/null
      /usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y > /dev/null
      apt-get install -y -q "postgresql-$version" > /dev/null
    fi
    if [ ! -d /data/postgres ]; then
      pg_dropcluster --stop "$version" main || true
      pg_createcluster -d /data/postgres "$version" main > /dev/null
    fi
    install -m 644 "$dir/postgres.conf" "/etc/postgresql/$version/main/conf.d/refhir-bench.conf"
    echo "host all all samenet scram-sha-256" > "/etc/postgresql/$version/main/pg_hba.bench"
    grep -q pg_hba.bench "/etc/postgresql/$version/main/pg_hba.conf" || echo "include pg_hba.bench" >> "/etc/postgresql/$version/main/pg_hba.conf"
    systemctl restart "postgresql@$version-main"
    : "${BENCH_DB_PASSWORD:?}"
    # On standard input, so that the password is in no process list.
    sql <<< "DO \$\$ BEGIN CREATE ROLE refhir LOGIN SUPERUSER; EXCEPTION WHEN duplicate_object THEN NULL; END \$\$;
             ALTER ROLE refhir PASSWORD '$BENCH_DB_PASSWORD';"
    # The prepared database stays as a template. A run works on a copy.
    if [ -e "$dir/refhir.dump" ] && [ "$(sql -c "SELECT count(*) FROM pg_database WHERE datname = 'prepared'")" = 0 ]; then
      sql -c "CREATE DATABASE restoring OWNER refhir"
      chmod a+r "$dir/refhir.dump"
      (cd / && runuser -u postgres -- pg_restore --no-owner --role=refhir -j 8 -d restoring "$dir/refhir.dump")
      sql -d restoring -c "VACUUM ANALYZE"
      sql -c "ALTER DATABASE restoring RENAME TO prepared"
    fi
    ;;
  reset)
    sql -c "DROP DATABASE IF EXISTS refhir WITH (FORCE)"
    case "$2" in
      prepared) sql -c "CREATE DATABASE refhir OWNER refhir TEMPLATE prepared STRATEGY file_copy" ;;
      empty) sql -c "CREATE DATABASE refhir OWNER refhir" ;;
      *) echo "postgres.sh: no state $2" >&2; exit 2 ;;
    esac
    sql -d refhir -c "CREATE EXTENSION IF NOT EXISTS pg_stat_statements"
    sql -c "CHECKPOINT"
    ;;
  *) echo "postgres.sh: install or reset" >&2; exit 2 ;;
esac
