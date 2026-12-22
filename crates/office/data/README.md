# Vendored data

- `presetShapeDefinitions.xml`: the preset shape geometry of ECMA-376 Part 1, Annex D,
  unmodified. Licence: `presetShapeDefinitions.LICENSE` (Apache-2.0, as distributed with
  the office2pdf 0.11.1 crate).
- `fonts/Carlito-*.ttf`: Carlito (metric-compatible with Calibri), from
  `github.com/google/fonts/ofl/carlito`. Licence: `fonts/Carlito-OFL.txt` (SIL OFL 1.1).
- `fonts/Caladea-*.ttf`: Caladea (metric-compatible with Cambria), from
  `github.com/google/fonts/ofl/caladea`. Licence: `fonts/Caladea-OFL.txt` (SIL OFL 1.1).

The fonts are subset to Latin, Greek, Cyrillic, punctuation, currency, letterlike symbols,
arrows, mathematical operators, geometric shapes, and Latin ligatures, with hinting
removed and every layout feature kept:

```sh
pyftsubset FONT.ttf --layout-features='*' --no-hinting \
  --unicodes='U+0000-036F,U+0370-03FF,U+0400-052F,U+1E00-1EFF,U+2000-206F,U+20A0-20CF,U+2100-214F,U+2190-21FF,U+2200-22FF,U+25A0-25FF,U+FB00-FB06'
```
