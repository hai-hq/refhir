#!/usr/bin/env bash
# Makes the benchmark's machines on AWS, in one zone, and removes them again.
#
#   bench/infra/aws.sh up            server, database and load machines
#   REPLICAS=2 bench/infra/aws.sh up and two replica machines
#   bench/infra/aws.sh down          removes everything `up` made
#
# This costs money for as long as the machines run. It uses your own AWS sign-in (the aws command
# line) and writes hosts.env, which setup.sh and reset.sh read. Every resource has the tag
# refhir-bench=$NAME, and `down` removes only what has that tag.
set -euo pipefail

NAME=${NAME:-refhir-bench}
REGION=${REGION:-us-east-1}
ZONE=${ZONE:-${REGION}a}
SERVER_TYPE=${SERVER_TYPE:-m6id.2xlarge} # 8 vCPU, 32 GB, local NVMe
LOAD_TYPE=${LOAD_TYPE:-c6i.4xlarge}      # 16 vCPU
REPLICAS=${REPLICAS:-0}
here=$(cd "$(dirname "$0")" && pwd)
hosts=${BENCH_HOSTS:-$here/hosts.env}
key=${BENCH_SSH_KEY:-$here/$NAME.pem}
export AWS_DEFAULT_REGION=$REGION AWS_PAGER=""

tags() { echo "ResourceType=$1,Tags=[{Key=refhir-bench,Value=$NAME},{Key=Name,Value=$NAME-$2}]"; }

up() {
  [ -e "$hosts" ] && { echo "$hosts exists: run '$0 down' first" >&2; exit 1; }
  local me vpc subnet group image ids
  me=$(curl --fail --silent --show-error https://checkip.amazonaws.com)
  subnet=$(aws ec2 describe-subnets --filters "Name=availability-zone,Values=$ZONE" Name=default-for-az,Values=true --query 'Subnets[0].SubnetId' --output text)
  vpc=$(aws ec2 describe-subnets --subnet-ids "$subnet" --query 'Subnets[0].VpcId' --output text)
  image=$(aws ssm get-parameter --name /aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id --query Parameter.Value --output text)
  [ -e "$key" ] || (umask 077; aws ec2 create-key-pair --key-name "$NAME" --tag-specifications "$(tags key-pair key)" --query KeyMaterial --output text > "$key")
  group=$(aws ec2 create-security-group --group-name "$NAME" --description "ReFHIR benchmark" --vpc-id "$vpc" --tag-specifications "$(tags security-group group)" --query GroupId --output text)
  # SSH from this address only. The machines reach each other on every port, and nobody else does.
  aws ec2 authorize-security-group-ingress --group-id "$group" --protocol tcp --port 22 --cidr "$me/32" > /dev/null
  aws ec2 authorize-security-group-ingress --group-id "$group" --protocol all --source-group "$group" > /dev/null

  umask 077
  {
    echo "BENCH_SSH_KEY=$key"
    echo "BENCH_SSH_USER=ubuntu"
    echo "BENCH_REGION=$REGION"
    echo "BENCH_ZONE=$ZONE"
    echo "BENCH_REPLICAS=$REPLICAS"
  } > "$hosts"
  local roles=(server database load) role type
  for n in $(seq 1 "$REPLICAS"); do roles+=("replica$n"); done
  for role in "${roles[@]}"; do
    type=$SERVER_TYPE; [ "$role" = load ] && type=$LOAD_TYPE
    ids=$(aws ec2 run-instances --image-id "$image" --instance-type "$type" --key-name "$NAME" --security-group-ids "$group" \
      --subnet-id "$subnet" --associate-public-ip-address --metadata-options HttpTokens=required \
      --block-device-mappings 'DeviceName=/dev/sda1,Ebs={VolumeSize=100,VolumeType=gp3}' \
      --tag-specifications "$(tags instance "$role")" --query 'Instances[0].InstanceId' --output text)
    aws ec2 wait instance-running --instance-ids "$ids"
    aws ec2 describe-instances --instance-ids "$ids" --query 'Reservations[0].Instances[0].[PublicIpAddress,PrivateIpAddress]' --output text |
      while read -r public private; do
        upper=$(echo "$role" | tr '[:lower:]' '[:upper:]')
        echo "${upper}_PUBLIC=$public"; echo "${upper}_PRIVATE=$private"; echo "${upper}_TYPE=$type"
        # The hourly price is not in the EC2 API. Write it here before a published run.
        echo "${upper}_PRICE_PER_HOUR=0"
      done >> "$hosts"
    echo "$role: $ids"
  done
  echo "wrote $hosts. Set the *_PRICE_PER_HOUR lines, then run bench/infra/setup.sh"
}

down() {
  local ids groups
  ids=$(aws ec2 describe-instances --filters "Name=tag:refhir-bench,Values=$NAME" Name=instance-state-name,Values=pending,running,stopping,stopped --query 'Reservations[].Instances[].InstanceId' --output text)
  if [ -n "$ids" ]; then
    echo "removing $ids"
    # shellcheck disable=SC2086  # one word for each id
    aws ec2 terminate-instances --instance-ids $ids > /dev/null
    # shellcheck disable=SC2086
    aws ec2 wait instance-terminated --instance-ids $ids
  fi
  groups=$(aws ec2 describe-security-groups --filters "Name=tag:refhir-bench,Values=$NAME" --query 'SecurityGroups[].GroupId' --output text)
  for group in $groups; do aws ec2 delete-security-group --group-id "$group" > /dev/null; done
  aws ec2 delete-key-pair --key-name "$NAME" > /dev/null
  rm -f "$hosts" "$key"
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  *) sed -n '2,11p' "$0" | cut -c3- >&2; exit 2 ;;
esac
