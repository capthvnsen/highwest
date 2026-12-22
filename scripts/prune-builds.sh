#!/bin/sh
# Removes what HighWest's own image builds left behind: unnamed build-stage images and the containers
# of failed builds. Six hours keeps a running build's layers and today's cache.
for kind in container image; do
  docker "$kind" prune -f --filter label=highwest.stage=build --filter "until=${1:-6h}" >/dev/null 2>&1 || true
done
