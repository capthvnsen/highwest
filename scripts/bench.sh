#!/bin/sh
# Release-mode speed bench in the pinned build image. Never runs cargo on the host.
set -eu
cd "$(dirname "$0")/.."
TARGET=highwest-target
IMAGE=$(docker build -q -t highwest-build:1.95.0 -f dev/build.Dockerfile dev 2>/dev/null)
docker run --rm --init --network none -v "$PWD":/work:ro -v "$TARGET":/target -w /work \
  -e CARGO_TARGET_DIR=/target -e CARGO_HOME=/cargo -e CARGO_TERM_COLOR=never "$IMAGE" \
  scripts/shared-target.sh 'cargo test --release --offline --locked -p highwest --test app bench_ -- --ignored --nocapture --test-threads=1'
