#!/usr/bin/env bash
# Builds release binaries into dist/<os>-<arch>/.
# The Windows cross-compile runs when MINGW_CC points at x86_64-w64-mingw32-gcc-posix.
set -euo pipefail
cd "$(dirname "$0")"

# Copy via rename so a running copy of the old binary does not block the update.
place() {
  mkdir -p "$(dirname "$2")"
  cp "$1" "$2.tmp"
  mv -f "$2.tmp" "$2"
}

cargo build --release
place target/release/copypaste dist/linux-x86_64/copypaste

if [ -n "${MINGW_CC:-}" ]; then
  CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$MINGW_CC" \
    cargo build --release --target x86_64-pc-windows-gnu
  place target/x86_64-pc-windows-gnu/release/copypaste.exe dist/windows-x86_64/copypaste.exe
fi
