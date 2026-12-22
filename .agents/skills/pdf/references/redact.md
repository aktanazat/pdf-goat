# Redact and prove the text is gone

`redact` removes matching text, clears image pixels under it, paints a black box and clears matching field values. `IN` the PDF, `W` an empty work dir.

## 1. Find every occurrence first

```bash
pdf-goat --agent search "$IN" "123-45-6789"
pdf-goat --agent text "$IN" --mask '\d{3}-\d{2}-\d{4}'
```

- `text --mask` is a dry run of a pattern: check it catches every variant (spaces, no dashes).

## 2. Redact

```bash
pdf-goat --agent redact "$IN" --find '\d{3}-\d{2}-\d{4}' -o "$W/redacted-1.pdf"
pdf-goat --agent redact "$W/redacted-1.pdf" --find 'Acme Corp' -o "$W/redacted.pdf"
```

- `regions` holds one rectangle per match: at least the `search` count. `removed` counts what came out (`glyphs`, `images`, `paths`, `annotations`, `widgets`); `glyphs: 0` means it missed.
- A selected region: repeat `--region PAGE:X0,Y0,X1,Y1` with `--if-sha256 SHA` (no `--find`). It deletes the widgets it touches, not just their values; a region that removed nothing is named in `warnings`. `--dry-run` does everything but write: per-region `removed`, and the `annotations` it would delete with their replies and popups.
- The candidate is reread first: if any glyph, image, path, annotation or widget other than the black box still shows in a selected area, nothing is written. A subset font (tagged or not) is rebuilt around the characters left and renumbered, so nothing of the removed ones stays in it; a font that keeps its numbering, or has no embedded program and keeps its codes, is named in `warnings`. A page that may still use such a font but cannot be read fails the command, named. New output paths only (a symlink there is refused, not followed, and `--dry-run` refuses one too); XFA refused. On a volume without exclusive rename (exFAT) an empty file holds the output's name until the finished file replaces it, with a warning.

## 3. Prove it

```bash
pdf-goat --agent search "$W/redacted.pdf" "123-45-6789"
pdf-goat --agent search "$W/redacted.pdf" "Acme Corp"
pdf-goat --agent text "$W/redacted.pdf"
pdf-goat --agent render "$W/redacted.pdf" --pages 1 --dpi 144 --clip 50,115,420,215 --mark 337.8,191.9,404.5,204.8 --mark 197.8,124.6,253.6,137.5 -o "$W/look"
```

- Searches `count: 0` and `text` lacks both values: necessary, not sufficient for claiming irreversible removal.

## 4. Clean what redaction does not touch

```bash
pdf-goat --agent security sanitize "$W/redacted.pdf" -o "$W/sanitized.pdf"
pdf-goat --agent meta strip "$W/sanitized.pdf" -o "$W/clean.pdf"
pdf-goat --agent meta get "$W/clean.pdf"
```

- `sanitize` keeps title and author; `meta strip` clears them. Values can also hide in bookmarks, links, attachments.

## 5. Scans

Regex needs a text layer (`ocr.md` first); `--region` works on image pixels directly.

```bash
pdf-goat --agent redact "$SCANTEXT" --find 'Revenue grew' -o "$W/scan-redacted.pdf"
pdf-goat --agent search "$W/scan-redacted.pdf" "Revenue grew"
pdf-goat --agent get images "$W/scan-redacted.pdf" -o "$W/scan-images"
```

- `--find` grows each box to the ink of the printed word it finds. Open the extracted image all the same: the words must be blank in it, tops and tails of letters too. Look at every box `warnings` lists, and at a few others: text far from its print can stand on another line. Cut what still shows with `--region`, a little larger than the word: a scan blurs its ink a few pixels past its edge. An OCR misread escapes the pattern: compare `text` with a render.
