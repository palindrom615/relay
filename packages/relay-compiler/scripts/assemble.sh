#!/usr/bin/env bash
# Assemble per-platform relay binaries into this package directory so
# `npm pack` / `npm publish` produce the single-package distribution
# (mirrors upstream relay-compiler: cli.js spawns the platform binary
# resolved by index.js).
#
# Usage:
#   scripts/assemble.sh <artifacts-dir>
#
# <artifacts-dir> must contain one subdirectory per platform, each
# holding the built binary, as produced by the fork's GitHub Actions
# workflow (.github/workflows/kotlin-npm-publish.yml) or by hand:
#
#   <artifacts-dir>/linux-x64/relay
#   <artifacts-dir>/linux-arm64/relay
#   <artifacts-dir>/macos-x64/relay
#   <artifacts-dir>/macos-arm64/relay
#   <artifacts-dir>/win-x64/relay.exe
#
# Missing platforms are skipped with a warning (a partial package only
# works on the platforms present); at least one binary is required.
# The copied binaries are build artifacts: do not commit them.
set -euo pipefail

ARTIFACTS_DIR="${1:?usage: assemble.sh <artifacts-dir>}"
PKG_DIR="$(cd "$(dirname "$0")/.." && pwd)"

copied=0
for platform in linux-x64 linux-arm64 macos-x64 macos-arm64 win-x64; do
  bin="relay"
  if [ "$platform" = "win-x64" ]; then
    bin="relay.exe"
  fi
  src="$ARTIFACTS_DIR/$platform/$bin"
  if [ -f "$src" ]; then
    mkdir -p "$PKG_DIR/$platform"
    cp "$src" "$PKG_DIR/$platform/$bin"
    chmod +x "$PKG_DIR/$platform/$bin"
    echo "assembled $platform/$bin"
    copied=$((copied + 1))
  else
    echo "warning: $src not found, skipping $platform" >&2
  fi
done

if [ "$copied" -eq 0 ]; then
  echo "error: no platform binaries found under $ARTIFACTS_DIR" >&2
  exit 1
fi
echo "assembled $copied platform binaries into $PKG_DIR"
