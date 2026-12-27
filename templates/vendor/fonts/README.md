# Fonts in the report

Every report embeds this icon font, as a base64 `data:` URL, so it looks the
same offline and loads nothing from the network. Its text is in the system's
own sans-serif.

- `icons.woff2`: Material Symbols Outlined by Google, made static at FILL 0,
  wght 200, GRAD 0, opsz 24, with only the icons the report draws. Apache
  License 2.0, in `LICENSE-Material-Symbols.txt`. From
  google/material-design-icons at 10ecc14790612ca8fd164e3f4ffe9c16fc50d5b7
  (`variablefont`).

It is a subset of the original (a modified version, as the licence allows)
and keeps all its name records, copyright included. Google's icon font has no
licence record, so `build.sh` writes Apache 2.0 and its URL into it.
`build.sh` rebuilds it, byte for byte with fonttools 4.69.1, and lists the
icons by codepoint.
