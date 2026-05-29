# Bundled fallback label font

Overlay label text is rendered with the system's default sans-serif, resolved
through fontconfig. `DejaVuSans-subset.ttf` is the fallback used when that
lookup finds nothing: analytics pipelines are often deployed in stripped-down
containers that ship no fonts and no fontconfig data, and without a fallback the
labels there would render as nothing at all. It is embedded into the plugin at
build time (`include_bytes!`), so it is always available.

Setting `GST_OVERLAYS_EMBEDDED_FONT` forces the embedded font even where the
system has one. The golden-image tests set it, because text rasterized with
whatever font a given machine provides is not reproducible.

It is a subset of DejaVu Sans restricted to printable ASCII plus Latin-1
Supplement (label text is ASCII; Latin-1 gives headroom for accented object
class names). Regenerated with:

```sh
pyftsubset /usr/share/fonts/TTF/DejaVuSans.ttf \
  --unicodes=U+0020-007E,U+00A0-00FF \
  --output-file=fonts/DejaVuSans-subset.ttf \
  --no-hinting --desubroutinize --name-IDs='*' --recalc-bounds
```

`LICENSE-DejaVu` is the DejaVu / Bitstream Vera license, which permits
redistribution and embedding.
