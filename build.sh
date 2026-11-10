#!/usr/bin/env bash
# Build everything: the Rust binaries and the C zero-copy pipeline.
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release
./gpu/build.sh
echo "binaries:"
echo "  target/release/swayrtc-capture"
echo "  target/release/swayrtc-probe"
echo "  gpu/zerocopy-capture"
