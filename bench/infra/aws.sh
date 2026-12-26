#!/usr/bin/env bash
# Makes the benchmark's machines on AWS, in one zone, and removes them again.
#
#   bench/infra/aws.sh up            server, database and load machines
#   REPLICAS=2 bench/infra/aws.sh up and two replica machines
#   DATABASE=0 bench/infra/aws.sh up no database machine, for SQLite runs
#   SETUP=medium-two bench/infra/aws.sh up   a setup of Suite D (bench/SUITE-D.md), in eu-north-1
#   bench/infra/aws.sh down          removes everything `up` made
#
# The setups of Suite D: small-sqlite, small-postgres, medium-one, medium-two, and m1-build (one
# load machine that builds the M1 data set). aws.sh refuses a setup that has more vCPU than QUOTA.
#
# This costs money for as long as the machines run. It uses your own AWS sign-in (the aws command
# line) and writes hosts.env, which setup.sh and reset.sh read. Every resource has the tag
# refhir-bench=$NAME, and `down` removes only what has that tag. When bucket.sh has made the
# research instance profile, the machines get it, and hosts.env names the bucket. The hourly price of
# each machine comes from the AWS Price List API, or else from prices.tsv. DRY_RUN=1 prints the AWS
# commands only.
set -euo pipefail

NAME=${NAME:-refhir-bench}
SETUP=${SETUP:-}
# A setup is a set of machine types, as bench/SUITE-D.md lists them. Its variables come first, so
# that a variable on the command line still wins.
case "$SETUP" in
  '') ;;
  small-sqlite) : "${SERVER_TYPE:=m8id.xlarge}" "${DATABASE:=0}" "${LOAD_TYPE:=c7i.xlarge}" ;;
  small-postgres) : "${SERVER_TYPE:=m8id.xlarge}" "${DATABASE_TYPE:=i4i.xlarge}" "${LOAD_TYPE:=c7i.xlarge}" ;;
  medium-one) : "${SERVER_TYPE:=m8id.2xlarge}" "${DATABASE_TYPE:=i4i.xlarge}" "${LOAD_TYPE:=c7i.xlarge}" ;;
  medium-two) : "${SERVER_TYPE:=m8id.xlarge}" "${REPLICAS:=1}" "${DATABASE_TYPE:=i4i.xlarge}" "${LOAD_TYPE:=c7i.xlarge}" ;;
  m1-build) : "${SERVER:=0}" "${DATABASE:=0}" "${LOAD_TYPE:=c6i.4xlarge}" "${LOAD_DISK:=800}" ;;
  *) echo "aws.sh: no setup $SETUP: use small-sqlite, small-postgres, medium-one, medium-two or m1-build" >&2; exit 2 ;;
esac
[ -z "$SETUP" ] || : "${REGION:=eu-north-1}"
REGION=${REGION:-us-east-1}
ZONE=${ZONE:-${REGION}a}
SERVER_TYPE=${SERVER_TYPE:-m6id.2xlarge} # 8 vCPU, 32 GB, local NVMe
LOAD_TYPE=${LOAD_TYPE:-c6i.4xlarge}      # 16 vCPU
LOAD_DISK=${LOAD_DISK:-200}              # GB, with room to build a data set
DATABASE_TYPE=${DATABASE_TYPE:-$SERVER_TYPE}
REPLICAS=${REPLICAS:-0}
DATABASE=${DATABASE:-1}
SERVER=${SERVER:-1}
QUOTA=${QUOTA:-16}                       # vCPU of on-demand standard instances that the account may run
here=$(cd "$(dirname "$0")" && pwd)
hosts=${BENCH_HOSTS:-$here/hosts.env}
prices=${BENCH_PRICES:-$here/prices.tsv}
key=${BENCH_SSH_KEY:-$here/$NAME.pem}
export AWS_DEFAULT_REGION=$REGION AWS_PAGER=""
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$here/lib.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if [ "$DRY_RUN" = 1 ]; then hosts=$work/hosts.env key=$work/key.pem; fi

# price TYPE: "USD-per-hour source date" for on-demand Linux in $REGION.
price() {
  local type=$1 list usd
  if command -v jq > /dev/null; then
    # The Price List API answers in us-east-1 only, for every region.
    list=$(run_out '' aws pricing get-products --region us-east-1 --service-code AmazonEC2 --filters \
      "Type=TERM_MATCH,Field=instanceType,Value=$type" "Type=TERM_MATCH,Field=regionCode,Value=$REGION" \
      Type=TERM_MATCH,Field=operatingSystem,Value=Linux Type=TERM_MATCH,Field=tenancy,Value=Shared \
      Type=TERM_MATCH,Field=preInstalledSw,Value=NA Type=TERM_MATCH,Field=capacitystatus,Value=Used \
      "Type=TERM_MATCH,Field=licenseModel,Value=No License required" --query 'PriceList[0]' --output text) || list=''
    usd=$(jq -r '[.terms.OnDemand[].priceDimensions[].pricePerUnit.USD] | if length == 1 then .[0] else empty end' <<< "$list" 2> /dev/null) || usd=''
    if awk -v p="$usd" 'BEGIN { exit !(p + 0 > 0) }'; then
      echo "$usd api $(date -u +%F)"
      return
    fi
    echo "the Price List API gave no price for $type in $REGION: using $prices" >&2
  else
    echo "no jq for the Price List API: using $prices" >&2
  fi
  awk -F '\t' -v t="$type" -v r="$REGION" '$1 == t && $2 == r && $3 + 0 > 0 { print $3, "table", $5; found = 1; exit } END { exit !found }' "$prices" && return
  echo "aws.sh: no price for $type in $REGION. Add it to $prices from https://aws.amazon.com/ec2/pricing/on-demand/" >&2
  return 1
}

# vcpus TYPE: the vCPU of an instance type.
vcpus() {
  case "$1" in
    m8id.xlarge | i4i.xlarge | c7i.xlarge) echo 4 ;;
    m8id.2xlarge | m6id.2xlarge | c6i.2xlarge) echo 8 ;;
    c6i.4xlarge) echo 16 ;;
    *) run_out 0 aws ec2 describe-instance-types --instance-types "$1" --query 'InstanceTypes[0].VCpuInfo.DefaultVCpus' --output text ;;
  esac
}

# The roles of the machines, and the type of each.
roles() {
  [ "$SERVER" = 0 ] || echo server
  echo load
  [ "$DATABASE" = 0 ] || echo database
  [ "$SERVER" = 0 ] || for n in $(seq 1 "$REPLICAS"); do echo "replica$n"; done
}
type_of() {
  case "$1" in
    load) echo "$LOAD_TYPE" ;;
    database) echo "$DATABASE_TYPE" ;;
    *) echo "$SERVER_TYPE" ;;
  esac
}

tags() { echo "ResourceType=$1,Tags=[{Key=refhir-bench,Value=$NAME},{Key=Name,Value=$NAME-$2}]"; }

up() {
  [ -e "$hosts" ] && { echo "$hosts exists: run '$0 down' first" >&2; exit 1; }
  local me vpc subnet group image ids bucket='' profile=() total=0 role type
  for role in $(roles); do
    type=$(type_of "$role")
    total=$((total + $(vcpus "$type")))
    price "$type" > "$work/price-$role" || exit 1
  done
  if [ "$total" -gt "$QUOTA" ]; then
    echo "aws.sh: these machines have $total vCPU, and the quota is $QUOTA (QUOTA)" >&2
    exit 1
  fi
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
    echo "BENCH_BUCKET_REGION=${BUCKET_REGION:-us-east-1}"
    echo "BENCH_SETUP=$SETUP"
    echo "BENCH_VCPU=$total"
  } > "$hosts"
  local disk cost
  for role in $(roles); do
    type=$(type_of "$role") disk=100 cost=$(cat "$work/price-$role")
    [ "$role" = load ] && disk=$LOAD_DISK
    ids=$(run_out "i-0$role" aws ec2 run-instances --image-id "$image" --instance-type "$type" --key-name "$NAME" --security-group-ids "$group" \
      --subnet-id "$subnet" --associate-public-ip-address --metadata-options HttpTokens=required ${profile[@]+"${profile[@]}"} \
      --block-device-mappings "DeviceName=/dev/sda1,Ebs={VolumeSize=$disk,VolumeType=gp3}" \
      --tag-specifications "$(tags instance "$role")" --query 'Instances[0].InstanceId' --output text)
    run aws ec2 wait instance-running --instance-ids "$ids"
    run_out '198.51.100.1 10.0.0.1' aws ec2 describe-instances --instance-ids "$ids" --query 'Reservations[0].Instances[0].[PublicIpAddress,PrivateIpAddress]' --output text |
      while read -r public private; do
        upper=$(echo "$role" | tr '[:lower:]' '[:upper:]')
        echo "${upper}_PUBLIC=$public"; echo "${upper}_PRIVATE=$private"; echo "${upper}_TYPE=$type"
        read -r usd source date <<< "$cost"
        echo "${upper}_PRICE_PER_HOUR=$usd"; echo "${upper}_PRICE_SOURCE=$source"; echo "${upper}_PRICE_DATE=$date"
      done >> "$hosts"
    echo "$role: $ids"
  done
  if [ "$DRY_RUN" = 1 ]; then echo "hosts.env would be:"; cat "$hosts"; return; fi
  echo "wrote $hosts. Next, run bench/infra/setup.sh"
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
  *) sed -n '2,18p' "$0" | cut -c3- >&2; exit 2 ;;
esac
