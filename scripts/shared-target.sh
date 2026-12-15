#!/bin/sh
# Runs one cargo command against the target volume every checkout on this machine shares.
# Cargo decides what to rebuild by file time, so another checkout's build of this project could
# pass for ours: hold a lock for the whole command and drop this project's own output first.
# The compiled dependencies, which are most of the build, stay and are reused.
set -eu
export CARGO_INCREMENTAL=0
exec flock /target/.highwest-lock sh -euc "scripts/verify-crates.sh .cargo-home /cargo >/dev/null
cargo clean -q --offline --locked --workspace
cargo clean -q --offline --locked --release --workspace
$1"
