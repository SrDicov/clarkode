#!/bin/sh
# Linker/CC wrapper for aarch64-unknown-linux-musl via zig cc (no cross-gcc needed).
# Usage: CC_aarch64_unknown_linux_musl=scripts/zigcc-aarch64.sh AR_aarch64_unknown_linux_musl="zig ar" \
#        CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=scripts/zigcc-aarch64.sh \
#        cargo build --release --target aarch64-unknown-linux-musl
exec python3 "$(dirname "$0")/zigcc-aarch64.py" "$@"
