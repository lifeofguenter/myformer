#!/usr/bin/env bash
# A transformed dump loads with util.loadDump, and comes out the same as
# `myformer import` of the original: both go into the test MySQL with the
# same secret and are compared table by table.
#
# Usage: tests/e2e.sh <myformer binary>
# MYFORMER_E2E_CONTAINER is the test MySQL's container, whose image carries
# mysqlsh; MYFORMER_TEST_MYSQL_ADDR where the binary reaches it.

set -euo pipefail

bin="${1:?usage: tests/e2e.sh <myformer binary>}"
container="${MYFORMER_E2E_CONTAINER:?MYFORMER_E2E_CONTAINER is not set}"
addr="${MYFORMER_TEST_MYSQL_ADDR:-127.0.0.1:13306}"
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "${work}"; docker exec "${container}" rm -rf /tmp/myformer-e2e' EXIT

export MYFORMER_SECRET=e2e
export MYSQL_PWD="${MYFORMER_TEST_MYSQL_PASSWORD:-root}"

# Prints a command's output only when it fails.
quiet() {
  local out
  if ! out="$("$@" 2>&1)"; then
    printf '%s\n' "${out}" >&2
    return 1
  fi
}

sql() {
  docker exec -e MYSQL_PWD="${MYSQL_PWD}" "${container}" mysql -uroot -N -e "$1"
}

state() {
  sql "CHECKSUM TABLE shop.users, shop.orders, shop.events, shop.\`odd name\`, shop.nothing EXTENDED;
       SELECT COUNT(*) FROM shop.user_emails;
       SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = 'shop';
       SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = 'shop';"
}

quiet "${bin}" transform -c "${here}/fixtures/myformer.yml" "${here}/fixtures/dump" "${work}/dump"
quiet "${bin}" import -c "${here}/fixtures/myformer.yml" \
  --host "${addr%:*}" --port "${addr##*:}" --flush "${here}/fixtures/dump"
state > "${work}/import.txt"

sql 'DROP DATABASE shop'
docker cp -q "${work}/dump" "${container}:/tmp/myformer-e2e"
quiet docker exec "${container}" mysqlsh --no-wizard '--credential-store-helper=<disabled>' \
  --uri "root:${MYSQL_PWD}@127.0.0.1:3306" --js \
  -e 'util.loadDump("/tmp/myformer-e2e", {progressFile: "", showProgress: false})'
state > "${work}/load-dump.txt"

diff "${work}/import.txt" "${work}/load-dump.txt"
echo "e2e: util.loadDump of the transformed dump matches the import"
