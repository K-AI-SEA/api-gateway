#!/bin/sh
# Lints and tests the Rust gateway, then runs the same calls through it and a reference image and requires equal answers.
#
#   ./parity.sh [reference image]          default: the .NET gateway built from this checkout
#   PARITY_ROUTES=/path/routes.json ./parity.sh   also calls every route of your own table
#
# Needs Docker on a Linux host; no Rust toolchain.
set -eu
cd "$(dirname "$0")"
image=${1:-api-gateway-reference}
[ $# -gt 0 ] || docker build -t "$image" ..
mkdir -p target/home
docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/src" -w /src -e CARGO_HOME=/src/target/home -e HOME=/src/target/home \
  -e RUSTUP_HOME=/usr/local/rustup rust:1.100.1-bookworm sh -c '
    set -e
    rustup component add rustfmt clippy >/dev/null 2>&1
    cargo fmt --check
    cargo clippy --release --all-targets --locked -- -D warnings
    cargo build --release --locked
    cargo test --release --locked
    cargo test --release --locked --test parity --no-run 2>&1 | sed -n "s/.*(\(target\/release\/.*parity[^)]*\)).*/\1/p" > target/parity-path
  '
# The reference image mounts its route file. Keep that in the checkout: a CI runner's Docker may not see /tmp.
mkdir -p target/tmp
export TMPDIR="$PWD/target/tmp"
GATEWAY_BIN="$PWD/target/release/api-gateway" GATEWAY_IMAGE="$image" "./$(cat target/parity-path)" reference --nocapture
