#!/usr/bin/env bash
# native-windows-dll-per-commit.yml: a commit that changes nothing the Windows library is built from
# (docs, the Dart and C# code, tests, other workflows) gets the library of the commit before it instead
# of the same build again (7-12 min).
#
#   GH_TOKEN=... REPO=owner/name dev/release/reuse_windows_dll.sh <full sha>      (from the checkout's root)
#
# Walks back from <sha> over the commits with the same inputs (at most 50) to the newest one whose release
# native-<commit> has every asset, and downloads them: target/release/seforim_search_native.dll and
# vc-runtime/. The library itself then says which commit it was built from (se_build_info's git_sha), and
# that commit's inputs are compared with <sha>'s once more. On success writes `built=<that commit>` to
# $GITHUB_OUTPUT. Anything else (inputs changed, no such release yet, a failed lookup, download or check)
# leaves `built` unset and exits 0: the workflow builds the commit.
set -uo pipefail
sha="$1"
dll=target/release/seforim_search_native.dll
runtime=(vcruntime140.dll vcruntime140_1.dll msvcp140.dll vcomp140.dll)

build() { echo "building $sha: $1"; rm -rf "$dll" vc-runtime; exit 0; }

# Every path is an input unless it is listed here as not one, so a new folder or file means a build.
# Of dev/ and .github/, the second list is what the build does read: the pinned FAISS, the runtime DLLs'
# scripts, the workspace members' manifests, the build's own workflow and action.
same_inputs() {
  git diff --quiet --ignore-submodules=none "$1" "$2" -- . ':(exclude)otzaria' ':(exclude)kitveihakodesh' \
    ':(exclude)dev' ':(exclude).github' ':(exclude,glob)*.md' &&
  git diff --quiet "$1" "$2" -- dev/faiss-prebuilt dev/release/vc_runtime.py dev/release/windows_imports.py \
    ':(glob)dev/**/Cargo.toml' .github/actions/checkout-engine-sources-and-faiss \
    .github/workflows/native-windows-dll-per-commit.yml
}

git fetch --quiet --depth=51 origin "$sha" || build "could not fetch its history"
from=""
for commit in $(git rev-list --first-parent --skip=1 --max-count=50 "$sha"); do
  same_inputs "$commit" "$sha" || build "the library's inputs differ from $commit's"
  # no release (yet), a draft, a lookup error: the commit before it may still have one
  names="$(gh release view "native-$commit" -R "$REPO" --json isDraft,assets \
    --jq 'select(.isDraft | not) | .assets[].name' 2>/dev/null)" || continue
  complete=1
  for f in "$(basename "$dll")" "${runtime[@]}" vc-runtime.sha256; do
    grep -qx "$f" <<<"$names" || complete=0
  done
  [ "$complete" = 1 ] && { from="$commit"; break; }
done
[ -n "$from" ] || build "no commit with the same inputs has a complete release yet"

rm -rf "$dll" vc-runtime
mkdir -p "$(dirname "$dll")" vc-runtime
gh release download "native-$from" -R "$REPO" -p "$(basename "$dll")" -D "$(dirname "$dll")" || build "download from native-$from failed"
gh release download "native-$from" -R "$REPO" "${runtime[@]/#/--pattern=}" --pattern=vc-runtime.sha256 -D vc-runtime || build "download from native-$from failed"
(cd vc-runtime && tr -d '\r' < vc-runtime.sha256 | sha256sum -c -) || build "native-$from's runtime DLLs do not match their sums"

built="$(python -I - "$dll" <<'EOF' | tr -d '\r'
import ctypes, json, os, sys
lib = ctypes.CDLL(os.path.abspath(sys.argv[1]))
lib.se_build_info.restype = ctypes.c_char_p
print(json.loads(lib.se_build_info())["git_sha"])
EOF
)" || build "native-$from's library does not load"
[[ "$built" =~ ^[0-9a-f]{40}$ ]] || build "native-$from's library names no commit"
same_inputs "$built" "$sha" || build "native-$from's library was built from $built, not found within 50 commits with the same inputs"
echo "native-$from's library, built from $built, has the same inputs as $sha"
echo "built=$built" >> "$GITHUB_OUTPUT"
