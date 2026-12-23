#!/usr/bin/env bash
# Makes the research bucket, and the role that lets the benchmark's machines use its bench/ prefix.
# The data sets and the results stay there after `aws.sh down`, which never removes the bucket.
#
#   bench/infra/bucket.sh create    the bucket, the role and its instance profile; it can run again
#   bench/infra/bucket.sh name      prints the name of the bucket
#
# The bucket is haihq-research-<account id>, or BUCKET. DRY_RUN=1 prints the AWS commands only.
set -euo pipefail

REGION=${REGION:-us-east-1}
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$here/lib.sh"
export AWS_DEFAULT_REGION=$REGION AWS_PAGER=""
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

account() { run_out '<account-id>' aws sts get-caller-identity --query Account --output text; }

create() {
  local bucket arn
  bucket=$(research_bucket "$(account)")
  arn=arn:aws:s3:::$bucket
  if exists aws s3api head-bucket --bucket "$bucket"; then
    echo "bucket $bucket exists"
  else
    local where=()
    [ "$REGION" = us-east-1 ] || where=(--create-bucket-configuration "LocationConstraint=$REGION")
    run aws s3api create-bucket --bucket "$bucket" ${where[@]+"${where[@]}"} > /dev/null
    run aws s3api wait bucket-exists --bucket "$bucket"
  fi
  # Private, encrypted at rest, and without versions: a key that is written again replaces the old one.
  run aws s3api put-public-access-block --bucket "$bucket" \
    --public-access-block-configuration BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
  run aws s3api put-bucket-encryption --bucket "$bucket" \
    --server-side-encryption-configuration '{"Rules":[{"ApplyServerSideEncryptionByDefault":{"SSEAlgorithm":"AES256"}}]}'
  run aws s3api put-bucket-policy --bucket "$bucket" --policy "$(policy_file bucket-policy '{"Version":"2012-10-17","Statement":[
    {"Sid":"TLSOnly","Effect":"Deny","Principal":"*","Action":"s3:*","Resource":["'"$arn"'","'"$arn"'/*"],
     "Condition":{"Bool":{"aws:SecureTransport":"false"}}}]}')"
  # The parts of an upload that stopped cost money and show in no listing.
  run aws s3api put-bucket-lifecycle-configuration --bucket "$bucket" --lifecycle-configuration "$(policy_file lifecycle '{"Rules":[
    {"ID":"abort-stopped-uploads","Status":"Enabled","Filter":{"Prefix":""},"AbortIncompleteMultipartUpload":{"DaysAfterInitiation":7}}]}')"
  run aws s3api put-bucket-tagging --bucket "$bucket" --tagging 'TagSet=[{Key=purpose,Value=research}]'

  if exists aws iam get-role --role-name "$RESEARCH_ROLE"; then
    echo "role $RESEARCH_ROLE exists"
  else
    run aws iam create-role --role-name "$RESEARCH_ROLE" --description "ReFHIR benchmark machines: the bench/ prefix of $bucket" \
      --tags Key=purpose,Value=research --assume-role-policy-document "$(policy_file trust '{"Version":"2012-10-17","Statement":[
      {"Effect":"Allow","Principal":{"Service":"ec2.amazonaws.com"},"Action":"sts:AssumeRole"}]}')" > /dev/null
  fi
  run aws iam put-role-policy --role-name "$RESEARCH_ROLE" --policy-name bench-prefix --policy-document "$(policy_file access '{"Version":"2012-10-17","Statement":[
    {"Sid":"List","Effect":"Allow","Action":"s3:ListBucket","Resource":"'"$arn"'","Condition":{"StringLike":{"s3:prefix":["bench/*"]}}},
    {"Sid":"ReadWrite","Effect":"Allow","Action":["s3:GetObject","s3:PutObject","s3:AbortMultipartUpload","s3:ListMultipartUploadParts"],
     "Resource":"'"$arn"'/bench/*"}]}')"
  local roles=0
  if exists aws iam get-instance-profile --instance-profile-name "$RESEARCH_ROLE"; then
    roles=$(run_out 1 aws iam get-instance-profile --instance-profile-name "$RESEARCH_ROLE" --query 'length(InstanceProfile.Roles)' --output text)
  else
    run aws iam create-instance-profile --instance-profile-name "$RESEARCH_ROLE" --tags Key=purpose,Value=research > /dev/null
  fi
  [ "$roles" != 0 ] || run aws iam add-role-to-instance-profile --instance-profile-name "$RESEARCH_ROLE" --role-name "$RESEARCH_ROLE"
  echo "bucket s3://$bucket and instance profile $RESEARCH_ROLE are ready. aws.sh up gives the profile to the machines."
}

case "${1:-}" in
  create) create ;;
  name) if [ -n "${BUCKET:-}" ]; then echo "$BUCKET"; else research_bucket "$(account)"; fi ;;
  *) sed -n '2,8p' "$0" | cut -c3- >&2; exit 2 ;;
esac
