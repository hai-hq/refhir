#!/usr/bin/env bash
# Sets up one machine (Ubuntu or Debian, as root). setup.sh copies it there and runs it.
#   setup-host.sh server | replica | database | load
set -euo pipefail
role=$1
dir=/opt/refhir-bench
# shellcheck source=/dev/null
. "$dir/machine.env"
export DEBIAN_FRONTEND=noninteractive

apt-get update -q
apt-get install -y -q chrony prometheus-node-exporter xfsprogs rsync ca-certificates curl > /dev/null
systemctl enable --now chrony
# The offset is only worth recording when the clock has settled.
chronyc -a makestep > /dev/null
chronyc waitsync 30 0.01 > /dev/null

# The local NVMe disk holds the data. A machine without one uses the root disk, and the run's
# machine record shows which disks it had.
mkdir -p /data
if ! mountpoint -q /data; then
  disk=$(lsblk -dpno NAME,TYPE,MODEL | awk '$2 == "disk" && /Instance Storage/ {print $1; exit}')
  if [ -n "$disk" ]; then
    # XFS copies a file by reference, so putting the prepared database back takes no time.
    blkid "$disk" > /dev/null || mkfs.xfs -q "$disk"
    mount -o noatime "$disk" /data
  fi
fi

# One socket for each client: Suite B opens tens of thousands from one machine.
cat > /etc/sysctl.d/90-refhir-bench.conf <<'CONF'
net.core.somaxconn = 65535
net.ipv4.tcp_max_syn_backlog = 65535
net.ipv4.ip_local_port_range = 1024 65535
net.ipv4.tcp_tw_reuse = 1
fs.file-max = 2097152
CONF
sysctl --system > /dev/null
printf '* soft nofile 1048576\n* hard nofile 1048576\n' > /etc/security/limits.d/90-refhir-bench.conf

process=refhir extra=''
case "$role" in
  database)
    process=postgres extra="--disk postgres=/data/postgres"
    "$dir/postgres.sh" install
    ;;
  load) process=rest,sync,replay,feed,garage ;;
  server) extra="--sqlite /data/run/refhir.sqlite --disk run=/data/run --disk search=/data/run/search" ;;
  replica) extra="--disk search=/data/run/search" ;;
esac
# The prepared database goes on the data disk, where server.sh copies it by reference at each reset.
if [ "$role" = server ] && mountpoint -q /data && [ -f "$dir/refhir.sqlite" ] && [ ! -L "$dir/refhir.sqlite" ]; then
  mkdir -p /data/prepared
  mv "$dir/refhir.sqlite" /data/prepared/refhir.sqlite
  ln -s /data/prepared/refhir.sqlite "$dir/refhir.sqlite"
fi
# A user unit, such as a long run that systemd-run starts, keeps running after the user logs out.
[ -z "${SUDO_USER:-}" ] || loginctl enable-linger "$SUDO_USER"
cat > /etc/systemd/system/refhir-bench-hostd.service <<UNIT
[Service]
EnvironmentFile=$dir/machine.env
ExecStart=$dir/hostd --listen $BENCH_LISTEN:9180 --role $BENCH_ROLE --process $process $extra
Restart=always
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable refhir-bench-hostd
systemctl restart refhir-bench-hostd
echo "$BENCH_ROLE is ready"
