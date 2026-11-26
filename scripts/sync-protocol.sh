#!/usr/bin/env bash
set -euo pipefail
if (( $# > 1 )) || [[ "${1:-}" != "" && "${1:-}" != --check ]]; then
  echo 'Usage: sync-protocol.sh [--check]' >&2
  exit 2
fi
cd "$(dirname "$0")/.."
[[ "$(.tools/buf --version)" == "$(cat proto/.buf-version)" ]] &&
  [[ "$(apps/forge/node_modules/.bin/protoc-gen-es --version)" == 'protoc-gen-es v2.14.0' ]] || {
    echo 'Install pinned generators with make protocol-setup' >&2
    exit 1
  }
output=$(mktemp -d)
trap 'rm -rf -- "$output"' EXIT
mkdir -p "$output/rust"
(
  cd proto
  ../.tools/buf build --as-file-descriptor-set -o "$output/rust/forge.binpb"
  ../.tools/buf generate --output "$output"
)
cargo run --locked --quiet -p forge-protocol --example generate -- "$output/rust"
python3 scripts/sync_protocol_artifacts.py "${1:---write}" "$output"
