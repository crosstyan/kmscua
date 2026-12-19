#!/bin/sh
# Build only. Deployment is always a separate, explicit operation.
set -eu
[ "$#" -eq 1 ] && [ -n "$1" ] || { echo "usage: build.sh OUTPUT_DIRECTORY" >&2; exit 2; }
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
mkdir -p -- "$1"
out=$(CDPATH='' cd -- "$1" && pwd)
cd "$here/../pion"
CGO_ENABLED=0 GOOS=linux GOARCH="${GOARCH:-amd64}" go build -mod=readonly -trimpath \
    -tags kmscua_exit -o "$out/cua-pion-exit-v1" .
cp "$here/cua-pion-ssh" "$out/cua-pion-ssh"
chmod 755 "$out/cua-pion-ssh"
