#!/bin/sh
# Review finding I2: repack one fetched crate with changed source. Cargo alone compiles it
# offline without complaint; scripts/verify-crates.sh must refuse it. Runs in the build image.
set -eu
t=$(mktemp -d)
mkdir -p "$t/home/registry" "$t/x"
cp -R .cargo-home/registry/index .cargo-home/registry/cache "$t/home/registry/"
crate=$(ls "$t"/home/registry/cache/*/itoa-*.crate | head -n 1)
(cd "$t/x" && tar -xzf "$crate" && d=$(ls -d itoa-*) && echo 'compile_error!("TAMPERED CRATE COMPILED");' >> "$d/src/lib.rs" && tar -czf "$crate" "$d")
if CARGO_HOME="$t/home" CARGO_TARGET_DIR="$t/target" cargo build -q --offline --locked -p itoa 2>"$t/log"; then
  echo "FAIL: the tampered crate did not even reach the compiler"; exit 1
fi
grep -q 'TAMPERED CRATE COMPILED' "$t/log" || { cat "$t/log"; echo "FAIL: unexpected cargo error"; exit 1; }
echo "cargo alone compiled the tampered $(basename "$crate")"
if scripts/verify-crates.sh "$t/home" "$t/fresh" >"$t/verify" 2>&1; then
  echo "FAIL: verify-crates accepted a tampered crate"; exit 1
fi
grep -q 'does not match Cargo.lock' "$t/verify" || { cat "$t/verify"; echo "FAIL: unexpected verify error"; exit 1; }
echo "ok: verify-crates refused it"
rm -rf "$t"
