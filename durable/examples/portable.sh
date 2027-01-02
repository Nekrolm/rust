#!/bin/sh
# Takes snapshots with each of several builds of `portable`, and restores them with all others. This
# needs Node, a linker for WebAssembly, and a standard library for wasm32-unknown-unknown:
#
#     ./x build library --target x86_64-unknown-linux-gnu,wasm32-unknown-unknown

set -eu
cd "$(dirname "$0")/.."
toolchain=${1:-+stage1}
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER="${WASM_LD:-wasm-ld}"

cargo "$toolchain" build --quiet --example portable
cargo "$toolchain" build --quiet --example portable --release
cargo "$toolchain" build --quiet --example portable --target wasm32-unknown-unknown

run() {
    build=$1
    shift
    case $build in
        wasm32) node examples/portable.mjs \
            target/wasm32-unknown-unknown/debug/examples/portable.wasm "$@" ;;
        *) "target/$build/examples/portable" "$@" ;;
    esac
}

expected="Ann paid 90 for 2 items, 0.2 kg [gift]"
restored=0
for from in debug release wasm32; do
    # From 10 on this is the future that holds references.
    for polls in 0 1 2 3 4 10 11 12 13 14; do
        snapshot=$(run "$from" save "$polls")
        for to in debug release wasm32; do
            result=$(run "$to" finish "$snapshot")
            if [ "$result" != "$expected" ]; then
                echo "from $from to $to after $polls polls: $result"
                exit 1
            fi
            restored=$((restored + 1))
        done
    done
done
echo "$restored snapshots restored"
