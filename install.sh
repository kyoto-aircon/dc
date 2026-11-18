#!/usr/bin/env bash
# build dc and install it as a native exe on PATH (no wrapper, no cd needed)
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release
cp target/release/dc.exe "$HOME/.local/bin/dc.exe"
echo "installed $HOME/.local/bin/dc.exe"
