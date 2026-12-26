#!/bin/sh
set -eu

# Publish each key atomically before dependent containers mount their files.
for key in forge/db forge/cursor forge/s3 identity/db identity/admin identity/first; do
  if [ ! -s "/keys/$key" ]; then
    head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "/keys/$key.tmp"
    [ "$(wc -c < "/keys/$key.tmp")" -eq 64 ]
    chmod 444 "/keys/$key.tmp"
    mv "/keys/$key.tmp" "/keys/$key"
  fi
done
