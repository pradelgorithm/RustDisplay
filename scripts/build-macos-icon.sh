#!/bin/bash
# Generate the Finder/installer icon from the original, editable brand asset.
# rsvg-convert is a packaging-only dependency; the application remains Rust-only.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <output.icns>" >&2
  exit 2
fi
for tool in rsvg-convert iconutil; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: $tool is required to generate the macOS icon; see docs/usage.md." >&2
    exit 1
  fi
done

output="$1"
work_dir="$(mktemp -d "${TMPDIR:-/tmp}/rustdisplay-icon.XXXXXX")"
trap 'rm -rf "$work_dir"' EXIT
iconset="$work_dir/RustDisplay.iconset"
mkdir -p "$iconset"

# Render each density directly from the vector, including the 1024px Retina image.
for size in 16 32 128 256 512; do
  for scale in 1 2; do
    pixels=$((size * scale))
    suffix=""
    if [ "$scale" -eq 2 ]; then suffix="@2x"; fi
    rsvg-convert --width "$pixels" --height "$pixels" \
      --output "$iconset/icon_${size}x${size}${suffix}.png" \
      assets/brand/rustdisplay-icon.svg
  done
done
mkdir -p "$(dirname "$output")"
iconutil --convert icns --output "$output" "$iconset"
