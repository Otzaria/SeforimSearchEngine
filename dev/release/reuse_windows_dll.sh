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

same_inputs() {
  dev/release/engine_inputs.sh --same "$1" "$2" &&
  git diff --quiet "$1" "$2" -- dev/release/vc_runtime.py dev/release/windows_imports.py \
    .github/workflows/native-windows-dll-per-commit.yml
}

git fetch --quiet --depth=51 origin "$sha" || build "could not fetch its history"
from=""
for commit in $(git rev-list --first-parent --skip=1 --max-count=50 "$sha"); do
  same_inputs "$commit" "$sha" || build "the library's inputs differ from $commit's"
  # no release (yet), a draft, a lookup error: the commit before it may still have one
  assets="$(gh api "repos/$REPO/releases/tags/native-$commit" \
    --jq 'select(.draft | not) | .assets[] | [.name, (.digest // "-")] | @tsv' 2>/dev/null)" || continue
  complete=1
  for f in "$(basename "$dll")" "${runtime[@]}" vc-runtime.sha256; do
    grep -Fq "$f"$'\t' <<<"$assets" || complete=0
  done
  digest="$(awk -F '\t' '$1 == "seforim_search_native.dll" {print $2}' <<<"$assets")"
  if [ "$complete" = 1 ] && [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
    from="$commit"
    break
  fi
done
[ -n "$from" ] || build "no commit with the same inputs has a complete release yet"

rm -rf "$dll" vc-runtime
mkdir -p "$(dirname "$dll")" vc-runtime
gh release download "native-$from" -R "$REPO" -p "$(basename "$dll")" -D "$(dirname "$dll")" || build "download from native-$from failed"
printf '%s  %s\n' "${digest#sha256:}" "$dll" | sha256sum -c - || build "native-$from's library does not match its published digest"
gh release download "native-$from" -R "$REPO" "${runtime[@]/#/--pattern=}" --pattern=vc-runtime.sha256 -D vc-runtime || build "download from native-$from failed"
for f in "${runtime[@]}"; do
  grep -Eq "^[a-f0-9]{64} [ *]${f//./[.]}[[:space:]]*$" vc-runtime/vc-runtime.sha256 || build "native-$from's runtime manifest lacks $f"
done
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
