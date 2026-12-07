#!/usr/bin/env bash
#
# Publishes the binaries the build jobs made as the release of the tag CI is
# building, each with its digest beside it, so a download can be checked
# against what was built. scripts/check-binary.sh has checked each one where
# it was built.

set -euo pipefail

tag="${1:-}"
if [[ -z "${tag}" ]]; then
  echo "usage: ${0##*/} <tag>" >&2
  exit 2
fi

: "${GH_TOKEN:?a token with write access to the repository is needed}"

# Every one or none: a release without one of them would look complete.
readonly assets=(
  myformer-linux-amd64
  myformer-linux-arm64
  myformer-darwin-arm64
  myformer-windows-amd64.exe
)

files=()
for asset in "${assets[@]}"; do
  if [[ ! -f "bin/${asset}" ]]; then
    echo "bin/${asset} is missing" >&2
    exit 1
  fi
  (cd bin && sha256sum "${asset}" > "${asset}.sha256")
  files+=("bin/${asset}" "bin/${asset}.sha256")
done

gh release create "${tag}" \
  --title "${tag}" \
  --generate-notes \
  "${files[@]}"

echo "released ${tag}"
