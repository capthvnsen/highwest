#!/bin/sh
# HighWest on an encrypted mount like a host would provide: gocryptfs in its own vault container with
# /dev/fuse, the decrypted view reaching the app container through an
# rshared bind. Proves WAL with exclusive locking and no -shm file, then kills the writer, the
# vault, and both, during writes, and checks every acknowledged row is there after restart.
# Everything it makes is named highwest-encmount-* and removed at the end.
set -eu
cd "$(dirname "$0")/.."
id=$(printf %s "$PWD" | shasum | cut -c1-8)
P=highwest-encmount-$id
BUILD=highwest-build:1.95.0
TARGET=highwest-target-$id
VAULT=highwest-vault:2.6.1
CHECK=highwest-check-$id
RUNTIME=gcr.io/distroless/cc-debian12@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
cleanup() {
  docker rm -f "$P-app" "$P-hw" >/dev/null 2>&1 || true
  # The decrypted view stays mounted on the shared path after the vault goes; unmount it first.
  docker exec "$P-vault" umount -l /m/p >/dev/null 2>&1 || true
  docker rm -f "$P-vault" >/dev/null 2>&1 || true
  if m=$(docker volume inspect -f '{{.Mountpoint}}' "$P-mnt" 2>/dev/null); then
    docker run --rm --network none --cap-add SYS_ADMIN --security-opt apparmor=unconfined -v "$m":/m:rshared \
      --entrypoint sh "$VAULT" -c 'umount -l /m/p 2>/dev/null; true' >/dev/null 2>&1 || true
  fi
  docker volume rm -f "$P-cipher" "$P-mnt" "$P-acks" >/dev/null 2>&1 || true
}
trap cleanup EXIT
cleanup
fail() { echo "FAIL: $*"; exit 1; }

docker build -q -t "$BUILD" -f dev/build.Dockerfile dev >/dev/null 2>&1
docker build -q -t "$VAULT" -f dev/vault.Dockerfile dev >/dev/null 2>&1
BIN=$(docker run --rm --network none -v "$PWD":/work:ro -v "$TARGET":/target -w /work -e CARGO_TARGET_DIR=/target -e CARGO_HOME=/cargo "$BUILD" \
  sh -c 'scripts/verify-crates.sh .cargo-home /cargo >/dev/null && cargo test --offline --locked -p highwest --test encrypted_mount --no-run 2>&1' \
  | grep -o '/target/debug/deps/encrypted_mount-[0-9a-f]*' | tail -n 1)
[ -n "$BIN" ] || fail "test binary not built"

docker volume create "$P-cipher" >/dev/null
docker volume create "$P-mnt" >/dev/null
docker volume create "$P-acks" >/dev/null
MNT=$(docker volume inspect -f '{{.Mountpoint}}' "$P-mnt")
KEY=$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')
docker run --rm --network none -v "$P-acks":/acks --entrypoint chmod "$VAULT" 0777 /acks
printf %s "$KEY" | docker run --rm -i --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  -v "$P-cipher":/cipher --entrypoint sh "$VAULT" -c 'gocryptfs -init -q -nosyslog -scryptn 10 -passfile /dev/stdin /cipher'

vault_up() {
  docker rm -f "$P-vault" >/dev/null 2>&1 || true
  docker run -d --name "$P-vault" --cap-add SYS_ADMIN --device /dev/fuse --security-opt apparmor=unconfined \
    --security-opt no-new-privileges --read-only --tmpfs /run:rw,mode=700,size=1m --tmpfs /tmp:rw,size=8m --network none \
    --memory 256m --memory-swap 256m --pids-limit 64 --restart no --stop-timeout 10 \
    -v "$P-cipher":/cipher -v "$MNT":/m:rshared --entrypoint sh "$VAULT" \
    -c 'umount -l /m/p 2>/dev/null; mkdir -p /m/p; rm -f /run/key; mkfifo -m 600 /run/key; exec gocryptfs -fg -q -nosyslog -allow_other -noexec -nosuid -nodev -passfile /run/key /cipher /m/p' >/dev/null
  printf %s "$KEY" | docker exec -i "$P-vault" sh -c 'timeout 25 sh -c "until [ -p /run/key ]; do sleep 0.02; done; cat > /run/key; until mountpoint -q /m/p; do sleep 0.02; done" && chmod 0777 /m/p'
  # The app's writable folder, owned by the app's user.
  docker exec "$P-vault" sh -c 'mkdir -p /m/p/highwest /m/p/release && chown 65532:65532 /m/p/highwest /m/p/release'
}
# Confinement flags for the app container, with a 64 MB memory limit.
CONFINE="--read-only --tmpfs /tmp:rw,noexec,nosuid,size=64m --cap-drop ALL --security-opt no-new-privileges --memory 64m --memory-swap 64m --cpus 1 --pids-limit 512"
app() {
  # shellcheck disable=SC2086
  docker run --network none $CONFINE --user 65532:65532 -v "$MNT/p/highwest":/data -v "$TARGET":/target:ro -v "$P-acks":/acks \
    -e HW_MOUNT_DIR=/data -e HW_ACKS=/acks/acks "$@"
}
test_run() { app --rm "$RUNTIME" "$BIN" --ignored --exact "$1" --nocapture --test-threads=1 2>&1 | grep -E -A4 'MOUNT |panicked' || true; }
writing() {
  docker rm -f "$P-app" >/dev/null 2>&1 || true
  app -d --name "$P-app" "$RUNTIME" "$BIN" --ignored --exact mount_writer --test-threads=1 >/dev/null
  sleep 3
}

vault_up
docker exec "$P-vault" sh -c 'grep " /m/p " /proc/mounts' | grep -q fuse.gocryptfs || fail "no gocryptfs mount"
echo "app side: $(app --rm --entrypoint /bin/sh "$VAULT" -c 'grep " /data " /proc/mounts')"
out=$(test_run mount_pragmas); echo "$out"; echo "$out" | grep -q 'MOUNT pragmas' || fail "pragmas"

echo "-- kill the writer during writes"
writing; docker kill "$P-app" >/dev/null
out=$(test_run mount_after_kill); echo "$out"; echo "$out" | grep -q 'MOUNT after kill' || fail "after killing the writer"

echo "-- kill the vault during writes, then start it again"
writing; docker kill "$P-vault" >/dev/null; sleep 0.5; docker rm -f "$P-app" >/dev/null; vault_up
out=$(test_run mount_after_kill); echo "$out"; echo "$out" | grep -q 'MOUNT after kill' || fail "after killing the vault"

echo "-- kill both at once during writes"
writing; docker kill "$P-app" "$P-vault" >/dev/null; docker rm -f "$P-app" >/dev/null; vault_up
out=$(test_run mount_after_kill); echo "$out"; echo "$out" | grep -q 'MOUNT after kill' || fail "after killing both"

echo "-- the release image on the mount: start, then SIGTERM"
docker image inspect "$CHECK" >/dev/null 2>&1 || fail "no $CHECK image: run scripts/test-release-image.sh first"
# shellcheck disable=SC2086
docker run -d --name "$P-hw" --network none $CONFINE -v "$MNT/p/release":/data -e HW_PUBLIC_URL=http://localhost -e HW_ISSUER=http://localhost \
  -e HW_INSTALL_ID=m -e HW_IDENTITY_URL=http://127.0.0.1:9/k "$CHECK" >/dev/null
sleep 1
docker logs "$P-hw" 2>&1 | grep -q 'ready in' || fail "release image did not start on the mount"
running=$(docker exec "$P-vault" ls /m/p/release | tr '\n' ' ')
docker stop -t 10 "$P-hw" >/dev/null
stopped=$(docker exec "$P-vault" ls /m/p/release | tr '\n' ' ')
echo "running: $running; after SIGTERM: $stopped"
case "$running" in *-shm*) fail "-shm while running";; esac
[ "$stopped" = "highwest.db " ] || fail "WAL not checkpointed and removed on stop: $stopped"
echo "ciphertext names: $(docker run --rm --network none -v "$P-cipher":/c:ro --entrypoint ls "$VAULT" /c | head -n 4 | tr '\n' ' ')"
echo "ok: encrypted mount"
