#!/bin/sh
# Builds the release image with no network and proves the test-only sign-in cannot be in it:
# the image adds exactly /highwest, /voice and /data to the pinned distroless base, and the binary
# carries none of dev-signer's text.
set -eu
cd "$(dirname "$0")/.."
BASE=gcr.io/distroless/cc-debian12@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
id=$(printf %s "$PWD" | shasum | cut -c1-8)
TAG=${1:-highwest-check-$id}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
scripts/prune-builds.sh
scripts/build-voice.sh
docker build -q --network none -t "$TAG" . >"$tmp/build.log" 2>&1 || { cat "$tmp/build.log"; exit 1; }
files() {
  c=$(docker create --entrypoint /never-run "$1")  # created only to list files, never started
  docker export "$c" | tar -t | sed 's|/$||' | sort > "$2"
  [ -z "${3:-}" ] || docker cp "$c:$3" "$tmp/bin" >/dev/null
  docker rm "$c" >/dev/null
}
files "$BASE" "$tmp/base"
files "$TAG" "$tmp/ours" /highwest
added=$(comm -13 "$tmp/base" "$tmp/ours" | tr '\n' ' ')
if [ "$added" != "data highwest voice " ]; then
  echo "FAIL: the release image adds more than /highwest, /voice and /data: $added"; exit 1
fi
if grep -a -q -e 'Local test sign-in' -e 'dev-signer' -e '_dev/signin' -e 'dev_person' "$tmp/bin"; then
  echo "FAIL: the release binary contains dev-signer text"; exit 1
fi
entry=$(docker image inspect -f '{{json .Config.Entrypoint}} {{.Config.User}}' "$TAG")
[ "$entry" = '["/highwest"] 65532:65532' ] || { echo "FAIL: entrypoint or user is $entry"; exit 1; }
echo "ok: release image adds only: $added; no dev-signer text; runs /highwest as 65532"
echo "binary $(wc -c < "$tmp/bin" | tr -d ' ') bytes, image $(docker image inspect -f '{{.Size}}' "$TAG") bytes"
