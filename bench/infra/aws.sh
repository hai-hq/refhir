#!/usr/bin/env bash
# Makes the benchmark's machines on AWS, in one zone, and removes them again.
#
#   bench/infra/aws.sh up            server, database and load machines
#   REPLICAS=2 bench/infra/aws.sh up and two replica machines
#   DATABASE=0 bench/infra/aws.sh up no database machine, for SQLite runs
#   bench/infra/aws.sh down          removes everything `up` made
#
# This costs money for as long as the machines run. It uses your own AWS sign-in (the aws command
# line) and writes hosts.env, which setup.sh and reset.sh read. Every resource has the tag
# refhir-bench=$NAME, and `down` removes only what has that tag. When bucket.sh has made the
# research instance profile, the machines get it, and hosts.env names the bucket. DRY_RUN=1 prints
# the AWS commands only.
set -euo pipefail

NAME=${NAME:-refhir-bench}
REGION=${REGION:-us-east-1}
ZONE=${ZONE:-${REGION}a}
SERVER_TYPE=${SERVER_TYPE:-m6id.2xlarge} # 8 vCPU, 32 GB, local NVMe
LOAD_TYPE=${LOAD_TYPE:-c6i.4xlarge}      # 16 vCPU
LOAD_DISK=${LOAD_DISK:-200}              # GB, with room to build a data set
REPLICAS=${REPLICAS:-0}
DATABASE=${DATABASE:-1}
here=$(cd "$(dirname "$0")" && pwd)
hosts=${BENCH_HOSTS:-$here/hosts.env}
key=${BENCH_SSH_KEY:-$here/$NAME.pem}
export AWS_DEFAULT_REGION=$REGION AWS_PAGER=""
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$here/lib.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if [ "$DRY_RUN" = 1 ]; then hosts=$work/hosts.env key=$work/key.pem; fi

tags() { echo "ResourceType=$1,Tags=[{Key=refhir-bench,Value=$NAME},{Key=Name,Value=$NAME-$2}]"; }

up() {
  [ -e "$hosts" ] && { echo "$hosts exists: run '$0 down' first" >&2; exit 1; }
  local me vpc subnet group image ids bucket='' profile=()
  me=$(run_out 203.0.113.10 curl --fail --silent --show-error https://checkip.amazonaws.com)
  subnet=$(run_out subnet-0example aws ec2 describe-subnets --filters "Name=availability-zone,Values=$ZONE" Name=default-for-az,Values=true --query 'Subnets[0].SubnetId' --output text)
  vpc=$(run_out vpc-0example aws ec2 describe-subnets --subnet-ids "$subnet" --query 'Subnets[0].VpcId' --output text)
  image=$(run_out ami-0example aws ssm get-parameter --name /aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id --query Parameter.Value --output text)
  if DRY_RUN_FOUND=${DRY_RUN_FOUND:-1} exists aws iam get-instance-profile --instance-profile-name "$RESEARCH_ROLE"; then
    profile=(--iam-instance-profile "Name=$RESEARCH_ROLE")
    bucket=$(research_bucket "$(run_out '<account-id>' aws sts get-caller-identity --query Account --output text)")
  else
    echo "no instance profile $RESEARCH_ROLE: the machines cannot use the research bucket (bench/infra/bucket.sh create)" >&2
  fi
  [ -e "$key" ] || (umask 077; run_out '<key material>' aws ec2 create-key-pair --key-name "$NAME" --tag-specifications "$(tags key-pair key)" --query KeyMaterial --output text > "$key")
  group=$(run_out sg-0example aws ec2 create-security-group --group-name "$NAME" --description "ReFHIR benchmark" --vpc-id "$vpc" --tag-specifications "$(tags security-group group)" --query GroupId --output text)
  # SSH from this address only. The machines reach each other on every port, and nobody else does.
  run aws ec2 authorize-security-group-ingress --group-id "$group" --protocol tcp --port 22 --cidr "$me/32" > /dev/null
  run aws ec2 authorize-security-group-ingress --group-id "$group" --protocol all --source-group "$group" > /dev/null

  umask 077
  {
    echo "BENCH_SSH_KEY=$key"
    echo "BENCH_SSH_USER=ubuntu"
    echo "BENCH_REGION=$REGION"
    echo "BENCH_ZONE=$ZONE"
    echo "BENCH_REPLICAS=$REPLICAS"
    echo "BENCH_BUCKET=$bucket"
  } > "$hosts"
  local roles=(server load) role type disk
  [ "$DATABASE" = 0 ] || roles+=(database)
  for n in $(seq 1 "$REPLICAS"); do roles+=("replica$n"); done
  for role in "${roles[@]}"; do
    type=$SERVER_TYPE disk=100
    [ "$role" = load ] && type=$LOAD_TYPE disk=$LOAD_DISK
    ids=$(run_out "i-0$role" aws ec2 run-instances --image-id "$image" --instance-type "$type" --key-name "$NAME" --security-group-ids "$group" \
      --subnet-id "$subnet" --associate-public-ip-address --metadata-options HttpTokens=required ${profile[@]+"${profile[@]}"} \
      --block-device-mappings "DeviceName=/dev/sda1,Ebs={VolumeSize=$disk,VolumeType=gp3}" \
      --tag-specifications "$(tags instance "$role")" --query 'Instances[0].InstanceId' --output text)
    run aws ec2 wait instance-running --instance-ids "$ids"
    run_out '198.51.100.1 10.0.0.1' aws ec2 describe-instances --instance-ids "$ids" --query 'Reservations[0].Instances[0].[PublicIpAddress,PrivateIpAddress]' --output text |
      while read -r public private; do
        upper=$(echo "$role" | tr '[:lower:]' '[:upper:]')
        echo "${upper}_PUBLIC=$public"; echo "${upper}_PRIVATE=$private"; echo "${upper}_TYPE=$type"
        # The hourly price is not in the EC2 API. Write it here before a published run.
        echo "${upper}_PRICE_PER_HOUR=0"
      done >> "$hosts"
    echo "$role: $ids"
  done
  if [ "$DRY_RUN" = 1 ]; then echo "hosts.env would be:"; cat "$hosts"; return; fi
  echo "wrote $hosts. Set the *_PRICE_PER_HOUR lines, then run bench/infra/setup.sh"
}

down() {
  local ids groups
  ids=$(run_out i-0example aws ec2 describe-instances --filters "Name=tag:refhir-bench,Values=$NAME" Name=instance-state-name,Values=pending,running,stopping,stopped --query 'Reservations[].Instances[].InstanceId' --output text)
  if [ -n "$ids" ]; then
    echo "removing $ids"
    # shellcheck disable=SC2086  # one word for each id
    run aws ec2 terminate-instances --instance-ids $ids > /dev/null
    # shellcheck disable=SC2086
    run aws ec2 wait instance-terminated --instance-ids $ids
  fi
  groups=$(run_out sg-0example aws ec2 describe-security-groups --filters "Name=tag:refhir-bench,Values=$NAME" --query 'SecurityGroups[].GroupId' --output text)
  for group in $groups; do run aws ec2 delete-security-group --group-id "$group" > /dev/null; done
  run aws ec2 delete-key-pair --key-name "$NAME" > /dev/null
  # The research bucket and its role are not this script's: they stay.
  run rm -f "$hosts" "$key"
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  *) sed -n '2,14p' "$0" | cut -c3- >&2; exit 2 ;;
esac
