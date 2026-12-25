#!/bin/sh
# Rebuilds the two fonts the report embeds, as small subsets, from Google's
# sources at the pinned commits below. Needs fonttools 4.69.1 and brotli
# (`pip install fonttools==4.69.1 brotli`): another version may write other
# bytes. Run it from anywhere; it writes
# manrope.woff2 and icons.woff2 beside itself. Review the diff in size: the
# report carries both, as base64, in every file.
#
# To add an icon, find its codepoint in the .codepoints file next to the font
# in google/material-design-icons, add it to ICONS below with its name, run
# this, and give it a class in templates/report.html (`.i-name::before`).
set -eu

# The same bytes on every run: fonttools takes the fonts' dates from this.
export SOURCE_DATE_EPOCH=1798156800
FONTTOOLS=$(python3 -c 'import fontTools; print(fontTools.version)')
[ "$FONTTOOLS" = 4.69.1 ] || echo "warning: fonttools $FONTTOOLS, not 4.69.1; review the bytes" >&2

HERE=$(cd "$(dirname "$0")" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# google/fonts at b31870aff700ab7a1d74fa0c6887d95beb9e0037 (ofl/manrope).
MANROPE=https://github.com/google/fonts/raw/b31870aff700ab7a1d74fa0c6887d95beb9e0037/ofl/manrope/Manrope%5Bwght%5D.ttf
# google/material-design-icons at 10ecc14790612ca8fd164e3f4ffe9c16fc50d5b7 (variablefont).
SYMBOLS=https://github.com/google/material-design-icons/raw/10ecc14790612ca8fd164e3f4ffe9c16fc50d5b7/variablefont/MaterialSymbolsOutlined%5BFILL,GRAD,opsz,wght%5D.ttf

# Icons by codepoint (they are drawn from CSS, so the page's text has no
# ligature words in it).
ICONS="
f083 warning
e88e info
efd6 schedule
e762 ads_click
e8d5 swap_vert
f8b6 error
eb8e terminal
e9e0 shield
e5c8 arrow_forward
e412 photo_camera
e745 edit_note
e242 format_list_numbered
e1c4 play_circle
e037 play_arrow
e034 pause
eb37 contrast
e518 light_mode
e51c dark_mode
ef7a search
e04b videocam
e899 lock
e5cc chevron_right
f1e3 south
e2c1 cloud_off
e8f5 visibility_off
e8f4 visibility
e14d content_copy
e5cf expand_more
e5ce expand_less
e152 filter_list
e89e open_in_new
e86f code
ead3 data_object
e902 http
e425 timer
f090 download
f09b upload
e668 check
e5cd close
e868 bug_report
e250 link
eaac cookie
e896 list
e873 description
e3f4 image
ea0b bolt
ea18 sync_alt
e31e computer
e935 calendar_today
e312 keyboard
e323 mouse
e5d8 arrow_upward
e5c4 arrow_back
e88b hourglass_empty
f1ce open_in_full
f1cf close_fullscreen
f704 right_panel_open
f729 bottom_panel_open
"
UNICODES=$(printf '%s\n' "$ICONS" | awk 'NF { printf "%sU+%s", sep, $1; sep = "," }')

curl -sSfL -o "$WORK/manrope.ttf" "$MANROPE"
curl -sSfL -o "$WORK/symbols.ttf" "$SYMBOLS"
# The sources as they were at those commits; anything else stops the build.
(cd "$WORK" && shasum -a 256 -c - <<'SUMS'
3ae11c49db0455a3cc33e37d380f20fdb8c7f8b41dc07625c177e3d87a9d6ae6  manrope.ttf
f7837ba8573d9a7a74931618ced8307bc81f96d49af296bf6c8052c772ed5282  symbols.ttf
SUMS
)

# Manrope: weights 400 to 600 (the report uses no others), Latin and the
# punctuation stepcast writes, with tabular figures. Name records are all
# kept: they carry the copyright and the licence.
fonttools varLib.instancer -q "$WORK/manrope.ttf" wght=400:600 -o "$WORK/manrope-400-600.ttf"
pyftsubset "$WORK/manrope-400-600.ttf" \
  --unicodes="U+0020-007E,U+00A0-00FF,U+2010-2027,U+2030-203A,U+2190-2193,U+2212,U+20AC,U+2122" \
  --layout-features+=tnum --name-IDs='*' --no-hinting --desubroutinize \
  --flavor=woff2 --output-file="$HERE/manrope.woff2"

# Material Symbols Outlined at the design system's settings (FILL 0, wght
# 200, GRAD 0, opsz 24), made static, with only the icons above.
fonttools varLib.instancer -q "$WORK/symbols.ttf" FILL=0 wght=200 GRAD=0 opsz=24 -o "$WORK/symbols-static.ttf"
pyftsubset "$WORK/symbols-static.ttf" --unicodes="$UNICODES" --layout-features='' \
  --name-IDs='*' --no-hinting --flavor=woff2 --output-file="$HERE/icons.woff2"

# Google's font carries no licence record; write Apache 2.0 into it, so the
# file says its licence wherever it goes.
python3 - "$HERE/icons.woff2" <<'PY'
import sys
from fontTools.ttLib import TTFont
path = sys.argv[1]
font = TTFont(path)
names = font["name"]
names.setName("Licensed under the Apache License, Version 2.0.", 13, 3, 1, 0x409)
names.setName("https://www.apache.org/licenses/LICENSE-2.0", 14, 3, 1, 0x409)
font.save(path)
PY

ls -l "$HERE/manrope.woff2" "$HERE/icons.woff2"
