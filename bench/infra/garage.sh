#!/usr/bin/env bash
# Runs Garage, a self-hosted S3-compatible store, on the load machine, for the compatibility cell
# of Suite D-5. It checks that ReFHIR works with a store other than AWS S3. Run it as root.
#
#   garage.sh up      starts Garage, makes a bucket and a key, and writes garage.env
#   garage.sh down    stops Garage and removes its data
#
# garage.env holds BENCH_OBJECTS_* lines for the harness. It is readable by root only.
set -euo pipefail
dir=${BENCH_DIR:-/opt/refhir-bench}
# shellcheck source=/dev/null
[ ! -e "$dir/machine.env" ] || . "$dir/machine.env"
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$(cd "$(dirname "$0")" && pwd)/lib.sh"
image=${GARAGE_IMAGE:-dxflrs/garage:v2.1.0}
data=${GARAGE_DATA:-/data/garage}
listen=${BENCH_LISTEN:-127.0.0.1}
bucket=refhir-bench

garage() { run docker exec garage /garage "$@"; }

up() {
  command -v docker > /dev/null || run apt-get install -y -q docker.io > /dev/null
  run systemctl enable --now docker
  run mkdir -p "$data/meta" "$data/data"
  umask 077
  if [ ! -e "$data/garage.toml" ]; then
    if [ "$DRY_RUN" = 1 ]; then shown cat ">" "$data/garage.toml"; else
      cat > "$data/garage.toml" <<TOML
metadata_dir = "/var/lib/garage/meta"
data_dir = "/var/lib/garage/data"
db_engine = "sqlite"
replication_factor = 1
rpc_bind_addr = "127.0.0.1:3901"
rpc_secret = "$(openssl rand -hex 32)"

[s3_api]
s3_region = "garage"
api_bind_addr = "0.0.0.0:3900"
TOML
    fi
  fi
  run docker rm -f garage > /dev/null 2>&1 || true
  run docker run -d --name garage --restart unless-stopped -p "$listen:3900:3900" \
    -v "$data/garage.toml:/etc/garage.toml:ro" -v "$data/meta:/var/lib/garage/meta" -v "$data/data:/var/lib/garage/data" "$image" > /dev/null
  sleep 3
  local node
  node=$(run_out 'node-id' docker exec garage /garage node id -q | cut -d@ -f1)
  garage layout assign -z bench -c 100G "$node" > /dev/null
  garage layout apply --version 1 > /dev/null 2>&1 || true
  garage bucket create "$bucket" > /dev/null 2>&1 || true
  local key id secret
  key=$(run_out 'Key ID: GK0example
Secret key: secret' docker exec garage /garage key create refhir-bench)
  id=$(awk '/Key ID/ {print $NF}' <<< "$key")
  secret=$(awk '/Secret key/ {print $NF}' <<< "$key")
  garage bucket allow --read --write --owner "$bucket" --key "$id" > /dev/null
  {
    echo "BENCH_OBJECTS_ENDPOINT=http://$listen:3900"
    echo "BENCH_OBJECTS_REGION=garage"
    echo "BENCH_OBJECTS_BUCKET=$bucket"
    echo "BENCH_OBJECTS_VERSION=${image##*:}"
    echo "REFHIR_S3_ACCESS_KEY_ID=$id"
    echo "REFHIR_S3_SECRET_ACCESS_KEY=$secret"
  } > "$dir/garage.env"
  [ -z "${SUDO_USER:-}" ] || chown "$SUDO_USER:" "$dir/garage.env"
  echo "Garage serves on http://$listen:3900. Its settings are in $dir/garage.env."
}

down() {
  run docker rm -f garage > /dev/null 2>&1 || true
  run rm -rf "$data" "$dir/garage.env"
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  *) sed -n '2,9p' "$0" | cut -c3- >&2; exit 2 ;;
esac
