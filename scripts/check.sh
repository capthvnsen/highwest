#!/bin/sh
# HighWest's checks. Every cargo step runs inside the pinned build image, never on the host.
# Only the build image and `fetch` have network, and `fetch` can write only to .cargo-home. The
# page scripts' tests run in a second pinned image.
# Every other step sees the checkout read-only (so no build script can touch src/, scripts/ or .git),
# compiles from a fresh CARGO_HOME holding crates checked against Cargo.lock, and writes only to
# the target volume, which every checkout on this machine shares (scripts/shared-target.sh).
# Usage: scripts/check.sh            all checks, then the release image test
#        scripts/check.sh fast       skip the release image test
#        scripts/check.sh PART       one part: code, tests or storage; `fetch` only gets the build image and crates
set -eu
PART=${1:-all}
case "$PART" in all|fast|code|tests|storage|fetch) ;; *) echo "FAIL: unknown part $PART"; exit 1 ;; esac
wants() {
  case "$PART $1" in "all "*|"fast code"|"fast tests"|"$1 $1") ;; *) return 1 ;; esac
}
cd "$(dirname "$0")/.."
TARGET=highwest-target
# Run by id, not by tag: another checkout's build can move the shared tag during this check.
IMAGE=$(docker build -q -t highwest-build:1.95.0 -f dev/build.Dockerfile dev 2>/dev/null)
echo "build image $IMAGE"

# --init: without it an interrupted step keeps running and keeps the shared target locked.
run() { docker run --rm --init --network none -v "$PWD":/work:ro -w /work -e CARGO_TERM_COLOR=never "$@"; }
cargo_step() {
  echo "== $1"; shift
  run -v "$TARGET":/target -e CARGO_TARGET_DIR=/target -e CARGO_HOME=/cargo \
    -e HW_VOICE="/work/.voice/$(docker version -f '{{.Server.Arch}}')/voice" "$IMAGE" \
    scripts/shared-target.sh "$*"
}
plain_step() { echo "== $1"; shift; run "$IMAGE" sh -c "$*"; }

echo "== fetch"
mkdir -p .cargo-home
docker run --rm -v "$PWD":/work:ro -v "$PWD/.cargo-home":/work/.cargo-home -w /work \
  -e CARGO_HOME=/work/.cargo-home -e CARGO_TERM_COLOR=never "$IMAGE" sh -c 'cargo fetch --locked && cargo deny fetch'
if wants code; then
  plain_step verify-crates 'scripts/verify-crates.sh .cargo-home /tmp/cargo'
  plain_step tampered-crate 'scripts/test-tampered-crate.sh'
  cargo_step read-only 'if touch src/.probe .cargo-home/.probe Cargo.lock 2>/dev/null; then echo "FAIL: a cargo step can write to the checkout"; exit 1; fi'
  cargo_step fmt 'cargo fmt --all --check'
  cargo_step clippy 'cargo clippy --offline --locked --workspace --all-targets -- -D warnings'
  cargo_step deny 'cargo deny --frozen check advisories bans sources licenses'
  # The page scripts run in a pinned Node image: no packages, no network, nothing written.
  echo "== page scripts"
  run node@sha256:0efee1e068d21f6edcab7fa8c962fc4ecd50d4e28727bc23963379b63ee318ab node --test tests/pages/pages.test.mjs
  plain_step brand 'grep -v "^#" BRAND.lock | sha256sum --strict --quiet -c -'
  plain_step contract 'sha256sum --strict --quiet -c contract/SHA256SUMS'
fi
if wants tests; then
  echo "== voice"; scripts/build-voice.sh
  cargo_step test 'cargo test --offline --locked --workspace'
fi
if wants storage; then
  echo "== release image"; scripts/test-release-image.sh
  echo "== encrypted mount"; scripts/test-encrypted-mount.sh
fi
echo "checks passed: $PART"
