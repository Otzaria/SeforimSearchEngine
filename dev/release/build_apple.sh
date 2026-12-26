#!/usr/bin/env bash
# Builds the published library of each named Apple target into out/, one after the other on this Mac
# (release.yml's job apple and mobile-builds.yml's job ios; GitHub gives us 5 macOS runners at a time).
#
#   dev/release/build_apple.sh <target name of dev/release/targets.py>...
#
# FEATURES (environment): extra cargo flags of the iOS targets (release.yml's mobile_faiss: false).
# A target that fails does not stop the ones after it; the script then exits 1 with their names.
set -uo pipefail
cd "$(dirname "$0")/../.."
[ $# -gt 0 ] || { sed -n '2,8p' "$0"; exit 2; }
git submodule update --init engine/tantivy engine/SeforimSemanticSearch || exit 1
mkdir -p out

build() ( # <name>: a subshell, so the environment of one target does not reach the next
  set -euo pipefail
  read -r triple built rel < <(python3 -I -c "import sys; sys.path.insert(0,'dev/release'); from targets import *; n=sys.argv[1]; print(next(t[1] for t in TARGETS if t[0]==n), built_file(n), release_file(n))" "$1")
  features=""; check=""
  if [[ "$1" == ios* ]]; then
    # One deployment target for rustc and the C code (zstd-sys): without it cc
    # builds for the runner's SDK and the device link misses ___chkstk_darwin.
    export IPHONEOS_DEPLOYMENT_TARGET=13.0
    features="${FEATURES:-}"
    case " $features " in *" --no-default-features "*) check=--no-faiss ;; esac
  fi
  OTZARIA_FAISS_DIR="$(dev/faiss-prebuilt/fetch_prebuilt.sh "$triple")"
  export OTZARIA_FAISS_DIR
  rustup target add "$triple"
  # shellcheck disable=SC2086 # flags
  cargo build --release --locked -p seforim-engine --target "$triple" $features
  lib="target/$triple/release/$built"
  if [[ "$1" == ios* ]]; then install_name_tool -id "@rpath/$built" "$lib"; fi
  cp "$lib" "out/$rel"
  # shellcheck disable=SC2086 # empty or one flag
  python3 -I -X utf8 dev/release/semantic_included.py "out/$rel" $check
)

failed=()
for name in "$@"; do
  echo "::group::$name"
  start=$SECONDS
  # not `build || ...`: bash ignores `set -e` inside a command whose status is tested
  build "$name"; rc=$?
  echo "::endgroup::"
  echo "$name: exit $rc, $(((SECONDS - start) / 60)) min $(((SECONDS - start) % 60)) s"
  [ $rc = 0 ] || { rm -f "out/"*"-$name.dylib"; failed+=("$name"); }
done
[ ${#failed[@]} = 0 ] || { echo "::error::not built: ${failed[*]}"; exit 1; }
