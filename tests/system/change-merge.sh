#!/usr/bin/env bash
# Exercise the installed CLI and ordinary Git against a disposable copy of a real repository.
# Requires an authenticated CLI session (or FORGE_TOKEN) and the server's trusted CA.
set -euo pipefail
FORGE_SERVER="${FORGE_SERVER:?FORGE_SERVER is required}"
FORGE_SERVER="${FORGE_SERVER%/}"
FORGE_OWNER="${FORGE_OWNER:?FORGE_OWNER is required}"
FORGE_MINI_SOURCE="${FORGE_MINI_SOURCE:?FORGE_MINI_SOURCE is required}"
FORGE_PROOF_ROOT="${FORGE_PROOF_ROOT:?FORGE_PROOF_ROOT is required}"
FORGE_BIN="$(realpath "${FORGE_BIN:-$HOME/.local/bin/forge}")"
mkdir -p "$FORGE_PROOF_ROOT"
WORKDIR="$(mktemp -d "$FORGE_PROOF_ROOT/merge-proof.XXXXXXXX")"
REPOSITORY_NAME="merge-proof-$(python3 -c 'import uuid; print(uuid.uuid4())')"
forge() { "$FORGE_BIN" "$@" --server "$FORGE_SERVER"; }
field() {
  python3 -c 'import json, sys
value = json.load(sys.stdin)
for key in sys.argv[1].split("."):
    value = value[key]
print(value)' "$1"
}
commit() { git add -- "$@"; git commit -m 'Forge merge proof'; }
expect_rejected() {
  local reason="$1"
  shift
  if "$@" >"$WORKDIR/rejected.txt" 2>&1; then
    echo "ERROR: expected rejection: $reason" >&2
    exit 1
  fi
  grep -F "$reason" "$WORKDIR/rejected.txt"
}

git clone --no-hardlinks "$FORGE_MINI_SOURCE" "$WORKDIR/source"
cd "$WORKDIR/source"
git remote remove origin
if [[ "$(git branch --show-current)" != main ]]; then git branch -m main; fi
git config user.name 'Forge Merge Proof'
git config user.email 'forge-merge-proof@example.com'
git config commit.gpgsign false
git config "credential.$FORGE_SERVER.helper" "!\"$FORGE_BIN\" auth git-credential"
git config "credential.$FORGE_SERVER.useHttpPath" true
printf 'first\nsecond\nthird\nfourth\nfifth\nsixth\nseventh\n' > FORGE_MERGE_PROOF.txt
commit FORGE_MERGE_PROOF.txt
forge repo create "$REPOSITORY_NAME" | tee "$WORKDIR/create.txt"
REMOTE="$FORGE_SERVER/$FORGE_OWNER/$REPOSITORY_NAME.git"
grep -Fx "remote: $REMOTE" "$WORKDIR/create.txt"
[[ "$(git remote get-url origin)" == "$REMOTE" ]]
forge issue create --title 'Merge commit closes this issue' > "$WORKDIR/issue.txt"
git switch -c feature/merge-proof
sed 's/^first$/FIRST/' FORGE_MERGE_PROOF.txt > FORGE_MERGE_PROOF.next
mv FORGE_MERGE_PROOF.next FORGE_MERGE_PROOF.txt
commit FORGE_MERGE_PROOF.txt
git push -u origin HEAD
forge change create --title 'Diverged CLI merge proof' --closes 1 --json > "$WORKDIR/change.json"
NUMBER="$(field number < "$WORKDIR/change.json")"
REVISION="$(field revision.number < "$WORKDIR/change.json")"
forge change review "$NUMBER" --comment --body 'Reviewed this exact revision'
git switch main
sed 's/^seventh$/SEVENTH/' FORGE_MERGE_PROOF.txt > FORGE_MERGE_PROOF.next
mv FORGE_MERGE_PROOF.next FORGE_MERGE_PROOF.txt
commit FORGE_MERGE_PROOF.txt
git push origin main
TARGET="$(git rev-parse HEAD)"
SOURCE_HEAD="$(git rev-parse feature/merge-proof)"
expect_rejected 'change revision is stale' forge change merge "$NUMBER" --revision "$REVISION"
forge change view "$NUMBER" --json > "$WORKDIR/current.json"
REVISION="$(field revision.number < "$WORKDIR/current.json")"
forge change review "$NUMBER" --comment --body 'Re-reviewed after target advancement'
KEY="$(python3 -c 'import uuid; print(uuid.uuid4())')"
forge change merge "$NUMBER" --revision "$REVISION" --idempotency-key "$KEY" --json > "$WORKDIR/merged.json"
forge change merge "$NUMBER" --revision "$REVISION" --idempotency-key "$KEY" --json > "$WORKDIR/replayed.json"
cmp "$WORKDIR/merged.json" "$WORKDIR/replayed.json"
MERGED="$(field head_commit_id < "$WORKDIR/merged.json")"
git fetch origin
[[ "$(git rev-parse origin/main)" == "$MERGED" ]]
[[ "$(git show -s --format=%P "$MERGED")" == "$TARGET $SOURCE_HEAD" ]]
[[ "$(git rev-parse "$MERGED^{tree}")" == "$(git merge-tree --write-tree "$TARGET" "$SOURCE_HEAD")" ]]
git fsck --full
forge issue view 1 | tee "$WORKDIR/closed-issue.txt"
grep -F -- '- State: closed' "$WORKDIR/closed-issue.txt"
forge change view "$NUMBER" --json > "$WORKDIR/landed.json"
[[ "$(field revision.head_commit_id < "$WORKDIR/landed.json")" == "$SOURCE_HEAD" ]]

git merge --ff-only origin/main
git switch -c feature/conflict-proof
printf 'source conflict\n' > FORGE_MERGE_PROOF.txt
commit FORGE_MERGE_PROOF.txt
git push -u origin HEAD
forge change create --title 'Conflict must not publish' --json > "$WORKDIR/conflict.json"
CONFLICT_NUMBER="$(field number < "$WORKDIR/conflict.json")"
git switch main
printf 'target conflict\n' > FORGE_MERGE_PROOF.txt
commit FORGE_MERGE_PROOF.txt
git push origin main
BEFORE="$(git rev-parse HEAD)"
expect_rejected 'branches conflict or have no common ancestor' forge change merge "$CONFLICT_NUMBER"
[[ "$(git ls-remote origin refs/heads/main | cut -f1)" == "$BEFORE" ]]
forge change view "$CONFLICT_NUMBER" --json > "$WORKDIR/conflict-open.json"
[[ "$(field state < "$WORKDIR/conflict-open.json")" == open ]]

# A tracked -merge attribute must reject even nonoverlapping text edits.
printf 'FORGE_ATTRIBUTE_PROOF.txt -merge\n' > .gitattributes
printf 'first\nsecond\nthird\nfourth\nfifth\nsixth\nseventh\n' > FORGE_ATTRIBUTE_PROOF.txt
commit .gitattributes FORGE_ATTRIBUTE_PROOF.txt
git push origin main
git switch -c feature/attribute-proof
sed 's/^first$/FIRST/' FORGE_ATTRIBUTE_PROOF.txt > FORGE_ATTRIBUTE_PROOF.next
mv FORGE_ATTRIBUTE_PROOF.next FORGE_ATTRIBUTE_PROOF.txt
commit FORGE_ATTRIBUTE_PROOF.txt
git push -u origin HEAD
forge change create --title 'Tracked attributes must prevent merge' --json > "$WORKDIR/attribute.json"
ATTRIBUTE_NUMBER="$(field number < "$WORKDIR/attribute.json")"
git switch main
sed 's/^seventh$/SEVENTH/' FORGE_ATTRIBUTE_PROOF.txt > FORGE_ATTRIBUTE_PROOF.next
mv FORGE_ATTRIBUTE_PROOF.next FORGE_ATTRIBUTE_PROOF.txt
commit FORGE_ATTRIBUTE_PROOF.txt
git push origin main
BEFORE="$(git rev-parse HEAD)"
if git merge-tree --write-tree main feature/attribute-proof > "$WORKDIR/attribute-git.txt" 2>&1; then
  echo 'ERROR: Git should reject the tracked -merge attribute' >&2
  exit 1
fi
expect_rejected 'branches conflict or have no common ancestor' forge change merge "$ATTRIBUTE_NUMBER"
[[ "$(git ls-remote origin refs/heads/main | cut -f1)" == "$BEFORE" ]]
forge change view "$ATTRIBUTE_NUMBER" --json > "$WORKDIR/attribute-open.json"
[[ "$(field state < "$WORKDIR/attribute-open.json")" == open ]]

# Leave a conflict-free divergent change for the interactive browser proof.
git switch -c feature/browser-proof
printf 'browser source\n' > FORGE_BROWSER_SOURCE.txt
commit FORGE_BROWSER_SOURCE.txt
git push -u origin HEAD
forge change create --title 'Diverged browser merge proof' --json > "$WORKDIR/browser.json"
git switch main
printf 'browser target\n' > FORGE_BROWSER_TARGET.txt
commit FORGE_BROWSER_TARGET.txt
git push origin main
printf 'proof_directory: %s\nrepository: %s/%s\n' "$WORKDIR" "$FORGE_OWNER" "$REPOSITORY_NAME"
printf 'browser_url: %s/%s/%s/pulls/%s\n' "$FORGE_SERVER" "$FORGE_OWNER" "$REPOSITORY_NAME" "$(field number < "$WORKDIR/browser.json")"
echo 'Forge CLI and real Git merge proof passed; browser change is ready.'
