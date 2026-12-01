#!/usr/bin/env bash
# Build a user-installable native archive for the running Linux architecture.
set -euo pipefail
out=$(realpath -m "${1:?pass an output directory}")
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
cargo build --release --locked --bin cowtree
target=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
name="cowtree-$(uname -s)-$(uname -m)-$(git describe --always --abbrev=12 --dirty)"
mkdir -p "$stage/$name"
install -m755 "$target/release/cowtree" "$stage/$name/cowtree"
install -m644 LICENSE docs/cowtree.md docs/cowtree-git.md docs/cowtree-environment.md docs/cowtree-validation.md docs/cowtree-source-benchmark.md "$stage/$name/"
file="$out/$name.tar.gz"
tar -czf "$stage/archive.tar.gz" -C "$stage" "$name"
mv -- "$stage/archive.tar.gz" "$file"
(cd "$out" && sha256sum -- "$(basename "$file")" > "$(basename "$file").sha256")
printf '%s\n' "$file"
