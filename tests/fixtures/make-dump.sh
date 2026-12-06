#!/usr/bin/env bash
# Rebuilds tests/fixtures/dump from schema.sql: a MySQL 8 server and its
# mysqlsh, dumping with the options the backups use, with small chunks so a
# table spans several.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
name="myformer-fixture-$$"

docker run -d --name "${name}" --tmpfs /var/lib/mysql -e MYSQL_ROOT_PASSWORD=root mysql:8 > /dev/null
trap 'docker rm -f -v "${name}" > /dev/null' EXIT

for _ in $(seq 1 120); do
  if docker exec "${name}" mysqladmin -uroot -proot -h127.0.0.1 ping > /dev/null 2>&1; then
    break
  fi
  if [ "$(docker inspect -f '{{.State.Running}}' "${name}")" != true ]; then
    docker logs --tail 20 "${name}" >&2
    exit 1
  fi
  sleep 1
done

if ! out="$(docker exec -i "${name}" mysql -uroot -proot < "${here}/schema.sql" 2>&1)"; then
  printf '%s\n' "${out}" >&2
  exit 1
fi
if ! out="$(docker exec "${name}" mysqlsh --uri root:root@127.0.0.1:3306 -C PREFERRED -c \
  "util.dump_schemas(['shop'], '/tmp/dump', compression='zstd;level=4', bytesPerChunk='128k', consistent=False, showProgress=False)" 2>&1)"; then
  printf '%s\n' "${out}" >&2
  exit 1
fi

rm -rf "${here}/dump"
docker cp "${name}:/tmp/dump" "${here}/dump"
chmod -R u=rwX,go=rX "${here}/dump"
