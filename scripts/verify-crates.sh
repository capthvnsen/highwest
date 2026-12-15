#!/bin/sh
# Copies fetched crates into a fresh CARGO_HOME and checks every registry crate in Cargo.lock
# against the SHA-256 that Cargo.lock records. Cargo never rechecks a cached crate, and a fresh
# home holds no unpacked sources, so what compiles is exactly what Cargo.lock names.
# Usage: scripts/verify-crates.sh <fetched CARGO_HOME> <new CARGO_HOME> [Cargo.lock]
set -eu
from=$1 to=$2 lock=${3:-Cargo.lock}
mkdir -p "$to/registry"
cp -R "$from/registry/index" "$from/registry/cache" "$to/registry/"
[ ! -d "$from/advisory-dbs" ] || cp -R "$from/advisory-dbs" "$to/"
set -- "$to"/registry/cache/*/
[ $# -eq 1 ] && [ -d "$1" ] || { echo "verify-crates: expected exactly one crate cache folder"; exit 1; }
sums=$(mktemp)
awk '/^\[\[package\]\]/ { n = ""; v = "" } /^name = / { n = $3 } /^version = / { v = $3 } /^checksum = / { print $3 "  " n "-" v ".crate" }' "$lock" | tr -d '"' > "$sums"
count=$(wc -l < "$sums")
[ "$count" -gt 0 ] || { echo "verify-crates: no checksums in $lock"; exit 1; }
if ! (cd "$1" && sha256sum --strict --quiet -c "$sums"); then
  echo "verify-crates: a fetched crate does not match Cargo.lock"; rm -f "$sums"; exit 1
fi
rm -f "$sums"
echo "verify-crates: $count crates match Cargo.lock"
