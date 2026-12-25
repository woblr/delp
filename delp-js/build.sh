#!/bin/sh
# Builds delp.wasm, and delp-scalar.wasm for engines without SIMD instructions.
set -eu
cd "$(dirname "$0")"
target=${CARGO_TARGET_DIR:-../target}

build() {
    RUSTFLAGS="${RUSTFLAGS:-} $2" cargo build --locked -p delp-capi --lib \
        --profile wasm --target wasm32-unknown-unknown --target-dir "$target"
    cp "$target/wasm32-unknown-unknown/wasm/delp_c.wasm" "$1.wasm"
}

build delp "-Ctarget-feature=+simd128"
build delp-scalar "-Ctarget-feature=-simd128"
