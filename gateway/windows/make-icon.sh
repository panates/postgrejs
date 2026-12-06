#!/bin/sh
# Renders postgrejs-gateway.ico from the SVGs beside it: postgrejs-small.svg, without the arrows,
# at 16 and 24 pixels, and postgrejs-gateway.svg at 32 to 256.
# Each size is a PNG inside the .ico, which Windows reads from Vista on. The .ico is committed, so
# a build needs neither tool; run this after changing an SVG. Needs rsvg-convert (librsvg) and
# python3.
set -eu

cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

for size in 16 24; do
  rsvg-convert -w "$size" -h "$size" postgrejs-small.svg -o "$tmp/$size.png"
done
for size in 32 48 64 128 256; do
  rsvg-convert -w "$size" -h "$size" postgrejs-gateway.svg -o "$tmp/$size.png"
done

python3 - "$tmp" postgrejs-gateway.ico <<'EOF'
import struct, sys
from pathlib import Path

sizes = [16, 24, 32, 48, 64, 128, 256]
images = [Path(sys.argv[1], f"{s}.png").read_bytes() for s in sizes]
# ICONDIR, then one ICONDIRENTRY per image (a width or height of 256 is written as 0), then the
# images themselves.
out = struct.pack("<HHH", 0, 1, len(images))
offset = 6 + 16 * len(images)
for size, png in zip(sizes, images):
    side = 0 if size == 256 else size
    out += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(png), offset)
    offset += len(png)
Path(sys.argv[2]).write_bytes(out + b"".join(images))
EOF
echo "wrote $(pwd)/postgrejs-gateway.ico"
