#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_HOME="${CARGO_HOME:-$PWD/.local/cargo}"
toolchain="$PWD/.local/rustup/toolchains/stable-$(uname -m)-unknown-linux-gnu/bin"
if [[ -x "$toolchain/cargo" && -z "${RUSTUP_HOME:-}" ]]; then
    export PATH="$toolchain:$PATH"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --locked -p vvv
cargo build --locked --release -p vvv -p vvv-net
cargo build --locked --release -p vvv-bridge -p vvv-gpu
cargo build --locked --release -p vvv-vdagent
cargo build --locked --release -p vvv-vnc
cargo build --locked --release -p vvv-rdp
