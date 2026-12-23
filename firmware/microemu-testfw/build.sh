#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -f "$HOME/export-esp.sh" ]]; then
    # shellcheck source=/dev/null
    source "$HOME/export-esp.sh"
fi
export PATH="$HOME/.local/bin:$PATH"

cd "$SCRIPT_DIR"

echo "==> Building microemu-testfw (release, xtensa-esp32s3-none-elf)..."
cargo build --release

ELF="$SCRIPT_DIR/target/xtensa-esp32s3-none-elf/release/microemu-testfw"
OUT="$SCRIPT_DIR/target/microemu-testfw-merged.bin"

echo "==> Generating 4MB merged flash image..."
espflash save-image \
    --chip esp32s3 \
    --merge \
    --flash-size 4mb \
    --flash-mode dio \
    "$ELF" \
    "$OUT"

ls -lh "$ELF" "$OUT"
echo "==> Done: $OUT"
