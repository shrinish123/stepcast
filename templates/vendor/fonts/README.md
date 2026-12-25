# Fonts in the report

Every report embeds these two fonts, as base64 `data:` URLs, so it looks the
same offline and loads nothing from the network.

- `manrope.woff2`: Manrope by The Manrope Project Authors, weights 400 to 600,
  Latin only, with tabular figures. SIL Open Font License 1.1, in
  `OFL-Manrope.txt`. From google/fonts at
  b31870aff700ab7a1d74fa0c6887d95beb9e0037 (`ofl/manrope`).
- `icons.woff2`: Material Symbols Outlined by Google, made static at FILL 0,
  wght 200, GRAD 0, opsz 24, with only the icons the report draws. Apache
  License 2.0, in `LICENSE-Material-Symbols.txt`. From
  google/material-design-icons at 10ecc14790612ca8fd164e3f4ffe9c16fc50d5b7
  (`variablefont`).

Both are subsets of the originals (modified versions, as the licences allow).
Each keeps all its name records, copyright included. Manrope's carry its
licence; Google's icon font has none, so `build.sh` writes Apache 2.0 and its
URL into it. Manrope's licence file says 2018 and its copyright record 2019:
both are as published upstream. `build.sh` rebuilds the two, byte for byte
with fonttools 4.69.1, and lists the icons by codepoint.
