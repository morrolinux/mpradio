#!/usr/bin/env bash
# Run a command inside the mpradio dev container with the repo mounted at /src.
# Examples:
#   tools/dev.sh cargo test
#   tools/dev.sh cargo build --release --target arm-unknown-linux-musleabihf
#   tools/dev.sh make -C buildroot-ext image      (see buildroot-ext/README.md)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${MPRADIO_DEV_IMAGE:-mpradio-dev}"
if ! podman image exists "$IMAGE"; then
    podman build -t "$IMAGE" -f "$ROOT/tools/Containerfile" "$ROOT/tools"
fi
TTY=()
[ -t 0 ] && TTY=(-it)
exec podman run --rm "${TTY[@]}" --userns=keep-id --security-opt label=disable \
    -v "$ROOT":/src -w /src \
    -v mpradio-cargo-registry:/opt/cargo/registry \
    -v mpradio-buildroot-dl:/br-dl \
    -e CARGO_TARGET_DIR=/src/target \
    "$IMAGE" "$@"
