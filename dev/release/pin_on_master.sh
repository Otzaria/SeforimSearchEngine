#!/usr/bin/env bash
# Commits a release's pinned hashes on top of the released commit and brings that commit to master.
#
#   dev/release/pin_on_master.sh <tag>     (release.yml, manual publish; after pin_hashes.py)
#
# Prints `PIN_SHA=<commit>` as its last line: the commit the release's tag goes on. Its only parent is
# the released (tested) commit and its only change is the hashes file, so the tag holds the tested
# sources and its own hashes, whatever happened on master since.
# - master still on the released commit: fast-forward to the pin commit.
# - master moved on from it during the run: the pin commit is merged into master (never a force push).
# Refused, with nothing pushed: the released commit is no longer in master's history, the merge
# conflicts or leaves the versions out of sync, or .github/workflows differs between the two (GitHub
# refuses the workflow token a tag on such a commit: see native-windows-dll-per-commit.yml).
set -euo pipefail
tag="$1"
root="$(cd "$(dirname "$0")/../.." && pwd)"
pins=otzaria/lib/native_asset_hashes.g.dart
fail() { echo "::error::$1: nothing was published; run the publish on the new master"; exit 1; }

cd "$root"
released="$(git rev-parse HEAD)"
git add "$pins"
git commit -q -m "Pin native library hashes for $tag"
pin="$(git rev-parse HEAD)"
next="$pin"
for attempt in 1 2 3; do
  if git push origin "$next:refs/heads/master"; then
    echo "PIN_SHA=$pin"
    exit 0
  fi
  echo "master did not take $next (attempt $attempt): merging the pin commit into the new master"
  if [ "$(git rev-parse --is-shallow-repository)" = true ]; then git fetch -q --unshallow origin master
  else git fetch -q origin master; fi
  master="$(git rev-parse FETCH_HEAD)"
  git merge-base --is-ancestor "$released" "$master" || fail "$released is no longer in master's history"
  git diff --quiet "$released" "$master" -- .github/workflows || fail "master moved to $master and changed .github/workflows"
  git checkout -q --detach "$master"
  git merge -q --no-ff -m "Merge the pinned native library hashes of $tag" "$pin" || fail "the pin commit conflicts with master $master"
  python3 -I -X utf8 dev/release/check_sync.py --tag "$tag" --pinned || fail "the pin commit does not fit master $master"
  next="$(git rev-parse HEAD)"
done
fail "master refused the push three times"
