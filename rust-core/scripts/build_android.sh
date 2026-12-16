#!/usr/bin/env bash
set -euo pipefail

# Build ShizuBoost v1.4.1 for Android 13-17 (arm64-v8a, 16KB ELF page-size aligned)
#
# Option A: Build directly on Android in Termux:
#   pkg install rust
#   ./scripts/build_android.sh
#
# Option B: Cross-compile from Linux/macOS with Android NDK + cargo-ndk:
#   rustup target add aarch64-linux-android
#   cargo install cargo-ndk
#   ANDROID_NDK_HOME=/path/to/ndk ./scripts/build_android.sh

TARGET="aarch64-linux-android"
API_LEVEL="${API_LEVEL:-33}"
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"

if command -v cargo-ndk >/dev/null 2>&1; then
    echo "Building with cargo-ndk (target=$TARGET, API=$API_LEVEL, 16KB page aligned)..."
    cargo ndk -t arm64-v8a -p "$API_LEVEL" build --release
    OUT_BIN="target/$TARGET/release/shizuboost"
else
    echo "Building natively with cargo (16KB page aligned)..."
    cargo build --release
    OUT_BIN="target/release/shizuboost"
fi

echo "Output: $OUT_BIN"

# Verify binary does not link Termux-only libraries inaccessible to UID 2000 (Shizuku shell)
if command -v readelf >/dev/null 2>&1; then
    if readelf -d "$OUT_BIN" | grep -E "libandroid-support|termux" >/dev/null 2>&1; then
        echo "[warn] Binary links a Termux-private shared library; UID 2000 may fail to load it."
        echo "       Consider building with Android NDK (cargo-ndk) for pure bionic linking."
    else
        echo "[ok] Pure bionic dynamic dependencies verified (safe for UID 2000)."
    fi
fi
