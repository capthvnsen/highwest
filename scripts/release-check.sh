#!/bin/bash
# H11 release check: every ordinary check, the release benches and budgets,
# the upgrade and restore proofs, both local architecture images, and a local multi-arch
# index digest. Nothing is pushed anywhere but a throwaway registry on localhost, which is
# removed before the script exits.
# HW_RELEASE_ARCH=amd64 or arm64, for a machine that builds only its own architecture: checks
# that one natively, tags it highwest-release:<arch> and leaves the index to whoever has both.
# HW_RELEASE_PART=one of PARTS below, for a machine that runs only that part while others run the
# rest: a release needs every part. Without it, every part runs here, one after another.
# HW_BENCH_ADVISORY=1 lets bench and start-time limits pass as advisory; the benches must still run.
set -euo pipefail
cd "$(dirname "$0")/.."
id=$(printf %s "$PWD" | shasum | cut -c1-8)
P=highwest-relcheck-$id
REG=$P-registry
STARTC=$P-start
TAG=$P-image
IMAGE=highwest-build:1.95.0
PARTS='code tests storage benches image'
PART=${HW_RELEASE_PART:-all}
bench_numbers=
INDEX_REPO=highwest-release-check
OUT=/tmp/highwest-release-check-$id.log
: >"$OUT"
log() { echo "$*" | tee -a "$OUT"; }
fail() { echo "FAIL: $*" | tee -a "$OUT" >&2; exit 1; }
cleanup() {
  docker rm -f "$STARTC" >/dev/null 2>&1 || true
  docker rm -f -v "$REG" >/dev/null 2>&1 || true
  docker volume rm -f "$P-data" "$P-bigdata" >/dev/null 2>&1 || true
}
trap cleanup EXIT

ONLY=${HW_RELEASE_ARCH:-}
[ -z "$ONLY" ] || [ "$ONLY" = "$(docker version -f '{{.Server.Arch}}')" ] || fail "HW_RELEASE_ARCH=$ONLY is not this machine's own architecture"

case " all $PARTS " in *" $PART "*) ;; *) fail "unknown part $PART" ;; esac
wants() { [ "$PART" = all ] || [ "$PART" = "$1" ]; }
# A part no machine runs would be a check nobody misses.
grep -qF "part: [${PARTS// /, }]" .github/workflows/release.yml || fail "release.yml does not run every part: $PARTS"

seconds() { date +%s; }
run_timed() {
  name=$1; shift
  start=$(seconds)
  "$@" 2>&1 | tee -a "$OUT" || fail "$name failed"
  end=$(seconds)
  echo $((end - start))
}

log "== checks: $PART"
case "$PART" in benches|image) checks=fetch ;; *) checks=$PART ;; esac
scripts/check.sh "$checks" 2>&1 | tee -a "$OUT" || fail "scripts/check.sh $checks failed"

if wants benches; then
  log "== release benches"
  if scripts/bench.sh 2>&1 | tee -a "$OUT"; then
    :
  elif [ "${HW_BENCH_ADVISORY:-}" = "1" ]; then
    log "numbers: release benches over budget on this machine (advisory)"
  else
    fail "release benches failed"
  fi
  grep '^BENCH ' "$OUT" | tail -n 30 | tee -a "$OUT"
  grep -q 'BENCH import 10,000 contacts' "$OUT" || fail "import bench did not run"
  grep -q 'BENCH export 10,000 contacts' "$OUT" || fail "export bench did not run"
  bench_numbers="$(grep 'BENCH import 10,000 contacts' "$OUT" | tail -n1); $(grep 'BENCH export 10,000 contacts' "$OUT" | tail -n1); "
fi

if wants storage; then
  log "== upgrade and restore proofs"
  # They also run in scripts/check.sh; naming them here makes a release failure point at the proof.
  id=$(printf %s "$PWD" | shasum | cut -c1-8)
  TARGET=highwest-target-$id
  docker run --rm --network none -v "$PWD":/work:ro -v "$TARGET":/target -w /work \
    -e CARGO_TARGET_DIR=/target -e CARGO_HOME=/cargo -e CARGO_TERM_COLOR=never "$IMAGE" \
    sh -c 'scripts/verify-crates.sh .cargo-home /cargo >/dev/null && cargo test --offline --locked the_h10_database_fixture_opens_with_every_table_intact && cargo test --offline --locked restore_before_any_text && cargo test --offline --locked refusal_after_restore' \
    2>&1 | tee -a "$OUT" || fail "upgrade or restore proof failed"
fi

if wants code; then
  log "== static asset budgets"
  gz() { cat "$@" | gzip -c | wc -c | tr -d ' '; }
  # budget NAME LIMIT FILE...: each limit is checked by name, and a missing file fails.
  budget() {
    name=$1 limit=$2
    shift 2
    for f in "$@"; do [ -s "$f" ] || fail "missing asset $f"; done
    size=$(gz "$@")
    [ "$size" -lt "$limit" ] || fail "$name gzip $size bytes is not under $limit"
    log "asset $name: gzip $size bytes, under $limit"
  }
  budget "hw.js (every page)" 6144 assets/hw.js
  budget "app.js (every page)" 1536 assets/app.js
  budget "phone.js (conversations, Today, phone notifications)" 2560 assets/phone.js
  budget "sw.js (phones)" 1792 assets/sw.js
  budget "canvas.js (workflow pages)" 3072 assets/canvas.js
  budget "bw.css + hw.css (every page)" 12544 assets/bw.css assets/hw.css
  budget "canvas.css (workflow pages)" 2624 assets/canvas.css
  budget "visit.js (customers' own websites)" 1024 assets/visit.js
  # A new script or style file needs its own line above.
  named="assets/app.js assets/bw.css assets/canvas.css assets/canvas.js assets/hw.css assets/hw.js assets/phone.js assets/sw.js assets/visit.js"
  found=$(find assets -maxdepth 1 \( -name '*.css' -o -name '*.js' \) | LC_ALL=C sort | tr '\n' ' ')
  [ "$found" = "$named " ] || fail "assets without a budget: $found"
fi

if ! wants image; then
  log "ok: release check passed for ${ONLY:-this machine}, part: $PART"
  log "numbers: $PART took ${SECONDS}s"
  exit 0
fi

build_arch() {
  arch=$1
  case "$arch" in
    arm64)
      rust_image=rust@sha256:d81582a30689ffafaa04e2a9e117d39cc5032cb12eee8d6a5f26b1f215c1e3e8
      distroless_image=gcr.io/distroless/cc-debian12@sha256:9ae6393649d0c55122c66fe6d4803b0d85b2d7b60b2b09b690ce80c086f40a83
      ;;
    amd64)
      rust_image=rust@sha256:6f9e63259f12e1e599296f5ecfed2bae46de4af0ee0525dd8b89c046e236d5c5
      distroless_image=gcr.io/distroless/cc-debian12@sha256:777e96cf322c46bc32aca926c263624c4dc8d7cf37e2fa65ba2c7e697318ebbb
      ;;
    *) fail "unknown architecture $arch" ;;
  esac
  log "== $arch image"
  scripts/build-voice.sh "$arch" 2>&1 | tee -a "$OUT" || fail "$arch voice build failed"
  start=$(seconds)
  docker build --network none --platform "linux/$arch" \
    --build-arg "RUST_IMAGE=$rust_image" --build-arg "DISTROLESS_IMAGE=$distroless_image" \
    -t "$TAG-$arch" . >"$OUT.$arch.build" 2>&1 &
  pid=$!
  ok=0
  while kill -0 "$pid" 2>/dev/null; do
    now=$(seconds)
    if [ $((now - start)) -gt 1800 ]; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      fail "$arch image build took more than 30 minutes"
    fi
    sleep 5
  done
  if wait "$pid"; then ok=1; fi
  end=$(seconds)
  elapsed=$((end - start))
  if [ "$ok" != 1 ]; then
    cat "$OUT.$arch.build" | tee -a "$OUT" >&2
    fail "$arch image build failed after ${elapsed}s"
  fi
  # The compressed size: `docker image inspect` gives this or the unpacked size, by the machine's image store.
  size=$(docker save "$TAG-$arch" | gzip -c | wc -c | tr -d ' ')
  gotarch=$(docker image inspect -f '{{.Architecture}}' "$TAG-$arch")
  [ "$gotarch" = "$arch" ] || fail "$arch image has architecture $gotarch"
  [ "$size" -lt 41943040 ] || fail "$arch image is $size bytes, over 40 MB"
  log "$arch image: $size bytes, architecture $gotarch, build ${elapsed}s"
  echo "$elapsed" >"$OUT.$arch.time"
  echo "$size" >"$OUT.$arch.size"
}

for a in ${ONLY:-arm64 amd64}; do build_arch "$a"; done

log "== binary size, start time and memory"
entry_image=$TAG-${ONLY:-arm64}
c=$(docker create --entrypoint /never-run "$entry_image")
docker cp "$c:/highwest" "$OUT.highwest-bin" >/dev/null
docker rm "$c" >/dev/null
bin_size=$(wc -c <"$OUT.highwest-bin" | tr -d ' ')
rm -f "$OUT.highwest-bin"
[ "$bin_size" -lt 18874368 ] || fail "binary is $bin_size bytes, over 18 MB"

docker volume create "$P-data" >/dev/null
docker run -d --name "$STARTC" -p 127.0.0.1::8080 --read-only --tmpfs /tmp:rw,noexec,nosuid,size=64m \
  --cap-drop ALL --security-opt no-new-privileges --memory 64m --memory-swap 64m \
  -v "$P-data":/data -e HW_PUBLIC_URL=http://localhost -e HW_ISSUER=http://localhost \
  -e HW_INSTALL_ID=release-check -e HW_IDENTITY_URL=http://127.0.0.1:9/k "$entry_image" >/dev/null
for n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  docker logs "$STARTC" 2>&1 | grep -q 'ready in' && break
  sleep 0.2
done
ready=$(docker logs "$STARTC" 2>&1 | sed -n 's/.*ready in \([0-9][0-9]*\) ms.*/\1/p' | head -n 1)
[ -n "$ready" ] || fail "release image never became ready"
if [ "$ready" -lt 100 ]; then
  :
elif [ "${HW_BENCH_ADVISORY:-}" = "1" ]; then
  log "numbers: empty-database start was ${ready}ms, over 100ms (advisory)"
else
  fail "empty-database start was ${ready}ms, over 100ms"
fi
port=$(docker inspect -f '{{(index (index .NetworkSettings.Ports "8080/tcp") 0).HostPort}}' "$STARTC")
for n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  [ "$(curl -fsS --max-time 1 "http://127.0.0.1:$port/healthz" 2>/dev/null || true)" = ok ] && break
  sleep 0.1
done
[ "$(curl -fsS --max-time 1 "http://127.0.0.1:$port/healthz" 2>/dev/null || true)" = ok ] || fail "/healthz did not answer ok"
sleep 60
mem=$(docker stats --no-stream --format '{{.MemUsage}}' "$STARTC" | sed 's/[MiB].*//' | head -n 1)
awk -v m="$mem" 'BEGIN { exit !(m < 15) }' || fail "idle memory ${mem}MiB is over 15MiB"
docker rm -f "$STARTC" >/dev/null
docker volume rm -f "$P-data" >/dev/null

# Starts the image on a 100 MB database of one KIND and sets `bigready`. What an upgrade keeps in
# memory must not grow with the data, whatever the data is:
#   activity  many rows no upgrade step rewrites: the copy is the work, and it is timed below
#   messages  one upgrade step (0020) rewrites nearly every page of them
#   photos    1 MB pieces, in the oldest database that can hold them
big_start() {
  kind=$1
  big="$OUT.big.db"
  cp tests/fixtures/h10-highwest.db "$big"
  python3 - "$big" "$kind" <<'PYSEED'
import glob, os, sqlite3, sys
path, kind = sys.argv[1:]
c = sqlite3.connect(path, isolation_level=None)
if kind == "photos":
    done = c.execute("PRAGMA user_version").fetchone()[0]
    for version, name in enumerate(sorted(glob.glob("migrations/*.sql")), 1):
        if version > done and os.path.basename(name) < "0071":
            c.execute("PRAGMA foreign_keys=OFF")
            c.executescript("BEGIN;%s;PRAGMA user_version=%d;COMMIT;" % (open(name).read(), version))
n = 0
while os.path.getsize(path) < 100 * 1024 * 1024:
    c.execute("BEGIN")
    if kind == "activity":
        c.executemany("INSERT INTO activity (at, actor, action, object, detail) VALUES (1, 'system', 'release-check', 'settings', ?)", [("x" * 1000,)] * 1000)
    elif kind == "messages":
        c.executemany("INSERT INTO messages (contact_id, channel, direction, our_id, from_addr, to_addr, body, state, author, created_at) VALUES (1, 'email', ?, ?, 'a@example.com', 'b@example.com', ?, ?, 'person:a@example.com', ?)",
            [("in" if i % 2 else "out", "release-check-%d" % i, "x" * 850, "received" if i % 2 else "failed", i) for i in range(n, n + 1000)])
        n += 1000
    else:
        c.executemany("INSERT INTO photos (message_id, state, created_at, kind, size, bytes) VALUES (1, 'kept', 1, 'image/jpeg', 1000000, ?)", [(os.urandom(1000000),) for _ in range(5)])
    c.execute("COMMIT")
c.close()
PYSEED
  [ "$(wc -c <"$big" | tr -d ' ')" -ge 104857600 ] || fail "100 MB of $kind was not made"
  docker volume create "$P-bigdata" >/dev/null
  # Fed over stdin, as some Docker setups cannot bind /tmp; the app's user must own the folder.
  docker run --rm -i --network none -v "$P-bigdata":/data --entrypoint sh "$IMAGE" \
    -c 'cat >/data/highwest.db && chown -R 65532:65532 /data' <"$big"
  rm -f "$big"
  docker run -d --name "$STARTC" --network none --read-only --tmpfs /tmp:rw,noexec,nosuid,size=64m \
    --cap-drop ALL --security-opt no-new-privileges --memory 64m --memory-swap 64m \
    -v "$P-bigdata":/data -e HW_PUBLIC_URL=http://localhost -e HW_ISSUER=http://localhost \
    -e HW_INSTALL_ID=release-check -e HW_IDENTITY_URL=http://127.0.0.1:9/k "$entry_image" >/dev/null
  # The upgrade first copies the whole database, so a slow disk can take many seconds. Wait them out
  # while the app still runs: the limit below judges the time, and a crash is told apart from it.
  for n in $(seq 900); do
    docker logs "$STARTC" 2>&1 | grep -q 'ready in' && break
    [ "$(docker inspect -f '{{.State.Running}}' "$STARTC")" = true ] || break
    sleep 0.2
  done
  bigready=$(docker logs "$STARTC" 2>&1 | sed -n 's/.*ready in \([0-9][0-9]*\) ms.*/\1/p' | head -n 1)
  if [ -z "$bigready" ]; then
    docker logs "$STARTC" 2>&1 | tail -n 20 | tee -a "$OUT"
    log "state: $(docker inspect -f '{{.State.Status}}, exit {{.State.ExitCode}}, out of memory {{.State.OOMKilled}}' "$STARTC")"
    step=$(docker logs "$STARTC" 2>&1 | grep '^upgrade: ' | tail -n 1 || true)
    fail "release image never became ready on 100 MB of $kind; last was \"${step:-before the upgrade}\""
  fi
  docker logs "$STARTC" 2>&1 | grep -c '^upgrade: step' >/dev/null || fail "100 MB of $kind was not upgraded"
  ! docker logs "$STARTC" 2>&1 | grep 'without a copy' || fail "100 MB of $kind was upgraded without a copy"
  docker rm -f "$STARTC" >/dev/null
  docker volume rm -f "$P-bigdata" >/dev/null
  log "100 MB of $kind: upgraded and ready in ${bigready}ms"
}

log "== 100 MB database starts"
big_start messages
big_start photos
big_start activity
if [ "$bigready" -lt 300 ]; then
  :
elif [ "${HW_BENCH_ADVISORY:-}" = "1" ]; then
  log "numbers: 100 MB database start was ${bigready}ms, over 300ms (advisory)"
else
  fail "100 MB database start was ${bigready}ms, over 300ms"
fi
log "binary $bin_size bytes; empty-database ready ${ready}ms and /healthz ok; 100 MB ready ${bigready}ms; idle memory ${mem}MiB after 60s"

if [ -n "$ONLY" ]; then
  docker tag "$entry_image" "highwest-release:$ONLY"
  log "ok: release check passed for $ONLY, part: $PART"
  log "numbers: ${bench_numbers}binary $bin_size bytes; $ONLY image $(cat "$OUT.$ONLY.size") bytes in $(cat "$OUT.$ONLY.time")s; start ${ready}ms empty, ${bigready}ms at 100 MB; idle memory ${mem}MiB"
  exit 0
fi

log "== throwaway localhost registry and multi-arch index"
docker image inspect registry@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373 >/dev/null 2>&1 || docker pull -q registry@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373 >/dev/null || fail "pinned registry image is unavailable"
docker rm -f -v "$REG" >/dev/null 2>&1 || true
docker run -d --name "$REG" -p 127.0.0.1::5000 registry@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373 >/dev/null
port=$(docker inspect -f '{{(index (index .NetworkSettings.Ports "5000/tcp") 0).HostPort}}' "$REG")
for n in 1 2 3 4 5 6 7 8 9 10; do curl -fsS "http://127.0.0.1:$port/v2/" >/dev/null 2>&1 && break; sleep 0.5; done
curl -fsS "http://127.0.0.1:$port/v2/" >/dev/null 2>&1 || fail "local registry did not start"
repo=127.0.0.1:$port/$INDEX_REPO
docker tag "$TAG-amd64" "$repo:amd64"
docker tag "$TAG-arm64" "$repo:arm64"
docker push -q "$repo:amd64" >/dev/null || fail "amd64 push to localhost registry failed"
docker push -q "$repo:arm64" >/dev/null || fail "arm64 push to localhost registry failed"
docker manifest rm "$repo:index" >/dev/null 2>&1 || true
docker manifest create --insecure "$repo:index" "$repo:amd64" "$repo:arm64" >/dev/null || fail "multi-arch index creation failed"
docker manifest annotate "$repo:index" "$repo:amd64" --arch amd64 --os linux >/dev/null || true
docker manifest annotate "$repo:index" "$repo:arm64" --arch arm64 --os linux >/dev/null || true
docker manifest push --insecure --purge "$repo:index" >/dev/null || fail "multi-arch index push to localhost registry failed"
digest=$(docker manifest inspect --insecure "$repo:index" 2>/dev/null | sha256sum | cut -d' ' -f1)
# Prefer the registry's own manifest digest; the JSON hash above is only a fallback for old clients.
head=$(curl -fsSI -H 'Accept: application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.index.v1+json' \
  "http://127.0.0.1:$port/v2/$INDEX_REPO/manifests/index" 2>/dev/null | tr -d '\r' | sed -n 's/^docker-content-digest: //ip' | head -n 1)
[ -n "$head" ] && digest=$head
case "$digest" in sha256:*) ;; *) digest=sha256:$digest;; esac
docker rm -f -v "$REG" >/dev/null
log "multi-arch index digest $digest"

log "ok: release check passed"
log "numbers: ${bench_numbers}binary $bin_size bytes; arm64 image $(cat "$OUT.arm64.size") bytes in $(cat "$OUT.arm64.time")s; amd64 image $(cat "$OUT.amd64.size") bytes in $(cat "$OUT.amd64.time")s; start ${ready}ms empty, ${bigready}ms at 100 MB; idle memory ${mem}MiB"
echo "INDEX $digest"
