#!/usr/bin/env bash
set -euo pipefail

FORGE_SERVER="${FORGE_SERVER:?FORGE_SERVER is required}"
FORGE_AUTH_ISSUER="${FORGE_AUTH_ISSUER:?FORGE_AUTH_ISSUER is required}"
FORGE_CA_CERT="${FORGE_CA_CERT:?FORGE_CA_CERT is required}"
FORGE_OWNER="${FORGE_OWNER:?FORGE_OWNER is required}"
FORGE_BIN="${FORGE_BIN:-target/release/forge}"
FORGE_SERVER="${FORGE_SERVER%/}"
FORGE_AUTH_ISSUER="${FORGE_AUTH_ISSUER%/}"

for command in git mktemp realpath sed timeout; do
  command -v "$command" >/dev/null 2>&1 || {
    echo "ERROR: required command '$command' is unavailable." >&2
    exit 1
  }
done
[[ -x "$FORGE_BIN" ]] || {
  echo "ERROR: Forge CLI is unavailable at '$FORGE_BIN'." >&2
  exit 1
}
[[ -f "$FORGE_CA_CERT" ]] || {
  echo "ERROR: Forge CA certificate is unavailable at '$FORGE_CA_CERT'." >&2
  exit 1
}
FORGE_BIN="$(realpath "$FORGE_BIN")"
FORGE_CA_CERT="$(realpath "$FORGE_CA_CERT")"

WORKDIR="$(mktemp -d)"
trap 'rm -rf -- "$WORKDIR"' EXIT INT TERM
mkdir "$WORKDIR/state"
printf 'server = "%s"\n\n[auth]\nissuer = "%s"\nca_cert = "%s"\n' \
  "$FORGE_SERVER" "$FORGE_AUTH_ISSUER" "$FORGE_CA_CERT" \
  >"$WORKDIR/state/config.toml"

export FORGE_STATE_DIR="$WORKDIR/state"
export GIT_CONFIG_GLOBAL="$WORKDIR/gitconfig"
export GIT_SSL_CAINFO="$FORGE_CA_CERT"
export GIT_TERMINAL_PROMPT=0
export SSL_CERT_FILE="$FORGE_CA_CERT"
unset FORGE_TOKEN

"$FORGE_BIN" auth login --device
"$FORGE_BIN" auth status | grep -Fx "logged in"
"$FORGE_BIN" auth setup-git

IDEMPOTENCY_KEY="$(</proc/sys/kernel/random/uuid)"
REPOSITORY_NAME="clean-machine-$IDEMPOTENCY_KEY"
git -C "$WORKDIR" init --initial-branch=main source
git -C "$WORKDIR/source" config user.name "Forge Clean Machine"
git -C "$WORKDIR/source" config user.email "forge-clean-machine@example.com"
printf 'Forge clean-machine proof\n' >"$WORKDIR/source/PROOF.txt"
git -C "$WORKDIR/source" add PROOF.txt
git -C "$WORKDIR/source" commit -m "Initial Forge commit"

CREATE_OUTPUT="$(cd "$WORKDIR/source" &&
  "$FORGE_BIN" repo create "$REPOSITORY_NAME" \
    --idempotency-key "$IDEMPOTENCY_KEY")"
REPOSITORY_ID="$(sed -n 's/^repository: //p' <<<"$CREATE_OUTPUT")"
REMOTE="$(sed -n 's/^remote: //p' <<<"$CREATE_OUTPUT")"
[[ "$REPOSITORY_ID" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] || {
  echo "ERROR: Forge CLI did not return a repository UUID." >&2
  exit 1
}
[[ "$REMOTE" == "$FORGE_SERVER/$FORGE_OWNER/$REPOSITORY_NAME.git" ]] || {
  echo "ERROR: Forge CLI returned an unexpected Git remote." >&2
  exit 1
}

INITIAL_ID="$(git -C "$WORKDIR/source" rev-parse HEAD)"
timeout --foreground 60s git clone "$REMOTE" "$WORKDIR/first-clone"
[[ "$(git -C "$WORKDIR/first-clone" rev-parse HEAD)" == "$INITIAL_ID" ]] || {
  echo "ERROR: first clone did not reproduce the created repository." >&2
  exit 1
}

git -C "$WORKDIR/first-clone" config user.name "Forge Clean Machine"
git -C "$WORKDIR/first-clone" config user.email "forge-clean-machine@example.com"
printf 'Forge clean-machine update\n' >>"$WORKDIR/first-clone/PROOF.txt"
git -C "$WORKDIR/first-clone" add PROOF.txt
git -C "$WORKDIR/first-clone" commit -m "Update Forge repository"
UPDATED_ID="$(git -C "$WORKDIR/first-clone" rev-parse HEAD)"
timeout --foreground 60s git -C "$WORKDIR/first-clone" push origin main
timeout --foreground 60s git clone "$REMOTE" "$WORKDIR/second-clone"
[[ "$(git -C "$WORKDIR/second-clone" rev-parse HEAD)" == "$UPDATED_ID" ]] || {
  echo "ERROR: second clone did not reproduce the pushed commit." >&2
  exit 1
}

echo "Forge clean-machine workflow passed for repository $REPOSITORY_ID."
