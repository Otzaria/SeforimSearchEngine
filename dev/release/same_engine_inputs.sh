#!/usr/bin/env bash
# Exit successfully when two commits have the same inputs for the default native build.
# Compare the committed trees, including submodule pins.
set -euo pipefail
git diff --quiet --ignore-submodules=none "$1" "$2" -- . ':(exclude)otzaria' ':(exclude)kitveihakodesh' \
  ':(exclude)dev' ':(exclude).github' ':(exclude,glob)*.md'
git diff --quiet "$1" "$2" -- dev/faiss-prebuilt ':(glob)dev/**/Cargo.toml' ':(glob)dev/**/build.rs' \
  .github/actions/checkout-engine-sources-and-faiss
