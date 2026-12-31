#!/bin/sh
# Tests the `voice` program and builds it to .voice/ARCH/voice, where the release image and the
# whole-call test find it. Only making the compiler image has network.
# Usage: scripts/build-voice.sh [amd64|arm64]    this machine's kind when not named
set -eu
cd "$(dirname "$0")/.."
ARCH=${1:-$(docker version -f '{{.Server.Arch}}')}
IMAGE=$(docker build -q --platform "linux/$ARCH" -f dev/voice.Dockerfile voice)
mkdir -p ".voice/$ARCH"
# Generic: a customer's processor can be older than the one that built it.
docker run --rm --init --network none --platform "linux/$ARCH" --user "$(id -u):$(id -g)" \
  -v "$PWD/voice":/src:ro -v "$PWD/.voice/$ARCH":/out -e HOME=/tmp -e BLOOD_CPU=generic "$IMAGE" \
  sh -c 'cp -r /packages/.cache /tmp/ && cp -r /src /tmp/voice && cd /tmp/voice && blood --frozen check && blood --frozen test && blood --frozen build -o /out/voice'
echo "voice $ARCH: $(wc -c <".voice/$ARCH/voice" | tr -d ' ') bytes"
