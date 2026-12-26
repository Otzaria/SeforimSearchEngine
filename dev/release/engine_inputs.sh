#!/usr/bin/env bash
# Compare committed native build inputs or hash the staged inputs for CI.
set -euo pipefail
cd "$(dirname "$0")/../.."
root_paths=(. ':(exclude)otzaria' ':(exclude)kitveihakodesh' ':(exclude)dev' ':(exclude).github' ':(exclude,glob)*.md')
build_paths=(dev/faiss-prebuilt ':(glob)dev/**/Cargo.toml' ':(glob)dev/**/build.rs' .github/actions/checkout-engine-sources-and-faiss)
case "${1:-}" in
  --same)
    [ $# = 3 ] || exit 2
    git diff --quiet --ignore-submodules=none "$2" "$3" -- "${root_paths[@]}"
    git diff --quiet "$2" "$3" -- "${build_paths[@]}"
    ;;
  --of)
    shift
    [ $# -gt 0 ] || exit 2
    git ls-files -sz --error-unmatch -- "$@" | git hash-object --stdin
    ;;
  '')
    [ $# = 0 ] || exit 2
    {
      git ls-files -sz -- "${root_paths[@]}"
      git ls-files -sz -- "${build_paths[@]}"
    } | git hash-object --stdin
    ;;
  *) exit 2 ;;
esac
