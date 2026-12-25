#!/bin/bash
# Temporary: finds what fills the memory at an upgrade.
set -uo pipefail
cd "$(dirname "$0")/.."
docker info 2>/dev/null | grep -i -e cgroup -e 'storage driver' -e 'root dir'
root=$(docker info -f '{{.DockerRootDir}}')
src=$(findmnt -no SOURCE -T "$root"); fs=$(findmnt -no FSTYPE -T "$root")
disk=/dev/$(lsblk -no PKNAME "$src" | head -n1)
echo "disk $disk ($src $fs) dirty: $(cat /proc/sys/vm/dirty_ratio) $(cat /proc/sys/vm/dirty_background_ratio)"; free -m
IMAGE=$(docker build -q -t highwest-build:1.95.0 -f dev/build.Dockerfile dev 2>/dev/null)
mkdir -p .cargo-home
docker run --rm -v "$PWD":/work:ro -v "$PWD/.cargo-home":/work/.cargo-home -w /work -e CARGO_HOME=/work/.cargo-home "$IMAGE" sh -c 'cargo fetch --locked' >/dev/null 2>&1
docker run --rm --network none -v "$PWD":/work:ro -w /work "$IMAGE" cargo fmt --all --check
rm -rf /tmp/base; mkdir /tmp/base; cp -r . /tmp/base/; cp scripts/probe-base-db.rs /tmp/base/src/db.rs
case "$ONLY" in
  arm64) r=rust@sha256:d81582a30689ffafaa04e2a9e117d39cc5032cb12eee8d6a5f26b1f215c1e3e8 d=gcr.io/distroless/cc-debian12@sha256:9ae6393649d0c55122c66fe6d4803b0d85b2d7b60b2b09b690ce80c086f40a83 ;;
  *) r=rust@sha256:6f9e63259f12e1e599296f5ecfed2bae46de4af0ee0525dd8b89c046e236d5c5 d=gcr.io/distroless/cc-debian12@sha256:777e96cf322c46bc32aca926c263624c4dc8d7cf37e2fa65ba2c7e697318ebbb ;;
esac
docker build --network none --build-arg RUST_IMAGE=$r --build-arg DISTROLESS_IMAGE=$d -t probe:new . >/tmp/new.log 2>&1 &
docker build --network none --build-arg RUST_IMAGE=$r --build-arg DISTROLESS_IMAGE=$d -t probe:old /tmp/base >/tmp/old.log 2>&1 &
docker run --rm --network none -v "$PWD":/work:ro -w /work -e CARGO_TARGET_DIR=/tmp/t "$IMAGE" sh -c \
  'scripts/verify-crates.sh .cargo-home /cargo >/dev/null && CARGO_HOME=/cargo cargo test --offline --locked --test app -- migrations_run_once an_upgrade_cut the_h10' 2>&1 | tail -n 60
wait
docker image inspect -f '{{.Id}}' probe:new probe:old || { tail -n 40 /tmp/new.log /tmp/old.log; exit 1; }
for f in "activity 100" "activity 400" "messages 100" "messages 400" "photos 400"; do set -- $f; python3 scripts/probe-seed.py $1 $2 /tmp/$1-$2.db; done
load() { docker volume rm -f probe >/dev/null; docker volume create probe >/dev/null
  docker run --rm -i -v probe:/data --entrypoint sh "$IMAGE" -c 'cat >/data/highwest.db && chown -R 65532:65532 /data && sync' <"$1"; }
begin() { # IMAGE LIMIT
  docker rm -f probe >/dev/null 2>&1
  docker run -d --name probe --network none --read-only --tmpfs /tmp:rw,noexec,nosuid,size=64m \
    --cap-drop ALL --security-opt no-new-privileges --memory 64m --memory-swap 64m ${2:+--device-write-bps $disk:$2} \
    -v probe:/data -e HW_PUBLIC_URL=http://localhost -e HW_ISSUER=http://localhost \
    -e HW_INSTALL_ID=release-check -e HW_IDENTITY_URL=http://127.0.0.1:9/k probe:$1; }
one() { # IMAGE FIXTURE LIMIT
  load /tmp/$2.db; sudo dmesg -C
  cid=$(begin "$1" "$3"); cg=$(ls -d /sys/fs/cgroup/system.slice/docker-$cid.scope 2>/dev/null)
  : >/tmp/stat; t=$(date +%s)
  while :; do
    { grep -E '^(anon|file|kernel|shmem|file_dirty|file_writeback|slab) ' "$cg/memory.stat"; echo "peak $(cat "$cg/memory.peak")"; } >>/tmp/stat 2>/dev/null
    docker logs probe 2>&1 | grep -q 'ready in' && break
    [ "$(docker inspect -f '{{.State.Running}}' probe)" = true ] || break
    [ $(($(date +%s) - t)) -lt 240 ] || break
  done
  echo "RESULT $1 $2 ${3:-full}: $(docker logs probe 2>&1 | tail -n1) | $(docker inspect -f '{{.State.Status}} {{.State.ExitCode}} oom={{.State.OOMKilled}}' probe) | $(awk '$2>m[$1]{m[$1]=$2} END{for(k in m) printf "%s=%.1f ", k, m[k]/1048576}' /tmp/stat)| $(($(date +%s) - t))s"
  sudo dmesg | grep -E 'invoked oom|anon |file |shmem|file_dirty|file_writeback|slab|Killed process|oom-kill' | cut -c1-200 | head -n 24
  docker rm -f probe >/dev/null
}
for r in 1 2 3; do for i in old new; do
  one $i activity-100 ""; one $i activity-100 20mb
done; done
for i in old new; do for f in activity-400 messages-100 messages-400 photos-400; do one $i $f ""; done; done
for i in old new; do one $i activity-100 5mb; one $i activity-400 20mb; one $i messages-400 40mb; one $i photos-400 20mb; done
echo "== kill and go on"
load /tmp/messages-100.db
for n in 1 2 3 4 5 6 7 8 9 10 11 12; do
  begin new 40mb >/dev/null; sleep "0.$((RANDOM % 9))"; sleep $((n / 3)); docker kill probe >/dev/null 2>&1
  echo "kill $n: $(docker logs probe 2>&1 | tail -n1) | $(sudo ls -s "$root/volumes/probe/_data" | tr '\n' ' ')"
  docker logs probe 2>&1 | grep -q 'ready in' && break
done
sudo cp -r "$root/volumes/probe/_data" /tmp/kill; sudo chmod -R a+rwX /tmp/kill
begin new "" >/dev/null; sleep 60; docker logs probe 2>&1 | tail -n 3; docker rm -f probe >/dev/null
for f in /tmp/kill/highwest.db*; do case $f in *-wal|*-shm|*.part) ;; *) python3 - "$f" <<'P'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
print(sys.argv[1], c.execute("pragma user_version").fetchone(), c.execute("pragma integrity_check").fetchone(), c.execute("select count(*) from messages").fetchone())
P
esac; done
echo "probe over"; exit 1
