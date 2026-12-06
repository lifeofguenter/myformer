#!/usr/bin/env bash
#
# Publishes the binary the build job copied out of the image as the release
# of the tag CI is building, with the digest beside it, so a download can be
# checked against what was built.

set -euo pipefail

tag="${1:-}"
if [[ -z "${tag}" ]]; then
  echo "usage: ${0##*/} <tag>" >&2
  exit 2
fi

: "${GH_TOKEN:?a token with write access to the repository is needed}"

readonly asset='myformer-linux-amd64'
readonly bin="bin/${asset}"

# The build has to have been given this version (make docker-build VERSION=):
# a release whose binary calls itself something else would install under one
# name and report another.
said="$("${bin}" --version)"
if [[ "${said}" != "myformer ${tag#v}" ]]; then
  echo "${bin} says \"${said}\", not \"myformer ${tag#v}\": build it with VERSION=${tag#v}" >&2
  exit 1
fi

(cd bin && sha256sum "${asset}" > "${asset}.sha256")

gh release create "${tag}" \
  --title "${tag}" \
  --generate-notes \
  "${bin}" "${bin}.sha256"

echo "released ${tag}"
