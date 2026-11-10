#!/usr/bin/env bash
# Build everything: the Rust binaries and the C zero-copy pipeline.
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release
./gpu/build.sh
echo "binaries:"
echo "  target/release/zerocap"
echo "  target/release/zerocap-probe"
echo "  gpu/zerocopy-capture"
