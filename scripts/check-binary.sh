#!/usr/bin/env bash
#
# Checks a release binary before it is published: that it names the version
# it was built as (VERSION; empty, dev), and that it loads nothing a plain
# system of its kind lacks. Its name says which system that is:
# myformer-<os>-<arch>[.exe].

set -euo pipefail

bin="${1:-}"
if [[ -z "${bin}" ]]; then
  echo "usage: ${0##*/} <binary>" >&2
  exit 2
fi

want="myformer ${VERSION:-dev}"
said="$("${bin}" version)"
if [[ "${said}" != "${want}" ]]; then
  echo "::error::${bin} says \"${said}\", not \"${want}\"" >&2
  exit 1
fi

case "${bin##*/}" in
  myformer-linux-*)
    # glibc and libgcc only: what every Debian host and the image have.
    # Anything else a dependency pulled in (OpenSSL, say) would not load
    # there. Without readelf the check would pass on nothing.
    command -v readelf > /dev/null
    extra="$(readelf -d "${bin}" \
      | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p' \
      | grep -vxE 'libc\.so\.6|libm\.so\.6|libgcc_s\.so\.1|ld-linux-(x86-64|aarch64)\.so\.[12]' || true)"
    ;;
  myformer-darwin-*)
    # The system's own libraries only: one from Homebrew would not be on
    # another Mac.
    command -v otool > /dev/null
    extra="$(otool -L "${bin}" | tail -n +2 | awk '{ print $1 }' \
      | grep -vE '^(/usr/lib|/System/Library)/' || true)"
    ;;
  myformer-windows-*)
    # Not checked: built with the C runtime linked in (+crt-static), it
    # needs only what Windows itself has.
    extra=''
    ;;
  *)
    echo "${bin}: not a release binary's name (myformer-<os>-<arch>)" >&2
    exit 2
    ;;
esac

if [[ -n "${extra}" ]]; then
  echo "::error::${bin} needs $(echo ${extra}), which a plain system does not have" >&2
  exit 1
fi

echo "${said}"
