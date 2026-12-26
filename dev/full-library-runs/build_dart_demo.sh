#!/usr/bin/env bash
# Builds a checkout's Dart demo (otzaria/demo, AOT bundle) around an engine library that is already built:
#   dev/full-library-runs/build_dart_demo.sh <checkout> <native library> <out dir>
# The demo's pubspec has `source: cargo`: Dart's build hook then runs cargo itself. The hook sees only
# part of the environment (no OTZARIA_FAISS_DIR / CARGO_TARGET_DIR), so cargo took nothing over from the
# build before it and compiled the engine again (4-7 min), for a library the benchmarks never load (they
# pass --native). Here the hook bundles the given library instead (`source: file`). The checkout's
# pubspec is put back afterwards.
set -euo pipefail
[ $# = 3 ] || { sed -n '2,9p' "$0"; exit 2; }
lib="$2"
mkdir -p "$3"
out="$(cd "$3" && pwd)"
[ -f "$lib" ] || { echo "no engine library: $lib" >&2; exit 1; }
lib="$(cd "$(dirname "$lib")" && pwd)/$(basename "$lib")"
# Windows: a native path (D:/a/...), which Dart reads
python_bin=python3
if command -v cygpath >/dev/null; then
  lib="$(cygpath -m "$lib")"
  out="$(cygpath -m "$out")"
  python_bin=python
fi
cd "$1/otzaria"
pubspec="$PWD/demo/pubspec.yaml"
keep="$(mktemp)"
cp "$pubspec" "$keep"
trap 'cp "$keep" "$pubspec"; rm -f "$keep"' EXIT
"$python_bin" -I -X utf8 - demo/pubspec.yaml "$lib" <<'PY'
import json
import sys
path, lib = sys.argv[1:]
text = open(path, encoding="utf-8").read()
old = "      source: cargo\n"
if text.count(old) != 1:
    sys.exit(f"{path}: expected one `source: cargo` user-define, found {text.count(old)}")
with open(path, "w", encoding="utf-8", newline="\n") as f:
    f.write(text.replace(old, f"      source: file\n      path: {json.dumps(lib, ensure_ascii=False)}\n"))
PY
dart pub get >/dev/null
cd demo
dart pub get >/dev/null
dart build cli -t bin/otzaria_demo.dart -o "$out"
ls "$out/bundle/bin" "$out/bundle/lib"
