#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
TARGET="${BIN_DIR}/soku"

cd "${PROJECT_DIR}"
cargo build --release --offline

mkdir -p "${BIN_DIR}"
install -m 755 "${PROJECT_DIR}/target/release/soku" "${TARGET}"
"${TARGET}" install-config

echo "Installed native Rust binary: ${TARGET}"
echo "Configured ~/.makepkg.conf for chunked AUR downloads"
echo "Tip: add 'alias paru=\"soku\"' to ~/.zshrc or ~/.bashrc"
