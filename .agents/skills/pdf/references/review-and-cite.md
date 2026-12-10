# Review a document and cite page plus rectangle

`IN` the PDF, `W` an empty work dir, both absolute. Numbers below come from a one-page A4 agreement.

## 1. Size it up

```bash
pdf-goat --agent info "$IN"
pdf-goat --agent preflight "$IN"
pdf-goat --agent inspect "$IN"
```

- `info`: `pages`, `needs_password`, `has_text` (file-level; false means look at page images, or OCR if searchable text is needed), `has_forms`, `page_sizes_pt`.
- `preflight`: `risk` and `findings[].code`.
- `inspect`: per page `rotation`, size, annotation/field/link counts; 25 pages at a time, follow `next_page` with `--start-page`.

## 2. Read it

```bash
pdf-goat --agent text "$IN"
pdf-goat --agent text "$IN" -o "$W/agreement.txt"
pdf-goat --agent text "$IN" --pages 1
```

- Long documents: write to a file (JSON then carries only `outputs`, counts) and Read it. `--layout` when columns matter.

## 3. Find and cite

```bash
pdf-goat --agent search "$IN" "1,200 USD"
pdf-goat --agent get text-blocks "$IN" --pages 1
```

- `search`: literal substring, ignores case, no regex. `hits[]` with `page`, `rect`; `truncated: true` means `--limit`/`--first` stopped it.
- `get text-blocks`: `blocks[]` with `rect` for citing a paragraph.
- Cite as: page 1, rect [139.9, 191.9, 193.3, 204.8] in points, top-left origin, y down.

```bash
pdf-goat --agent render "$IN" --pages 1 --dpi 144 --clip 50,180,420,215 --mark 139.9,191.9,193.3,204.8 -o "$W/cite"
```

- Open `outputs[0]` and look. On a rotated page drop `--clip` (SKILL.md).

## 4. Find by meaning

```bash
pdf-goat --agent setup status
pdf-goat --agent search "$IN" "monthly fee" --meaning
```

- `installed: false`: run `pdf-goat --agent setup meaning` once (~30 MB). Scores only rank: read every ranked hit's text until the scores stop being relevant.

## 5. Mark up a review

```bash
pdf-goat --agent annotate highlight "$IN" --find "1,200 USD" -o "$W/review-1.pdf"
pdf-goat --agent annotate note "$W/review-1.pdf" --page 1 --at 196,192 --text "Check this amount against the order form." -o "$W/review-2.pdf"
pdf-goat --agent annotate list "$W/review-2.pdf"
```

- `marks: 0` means not found.
- Only selected occurrences: repeat `--quad PAGE:ULX,ULY,URX,URY,LLX,LLY,LRX,LRY --if-sha256 SHA` instead of `--find`, every selected range, to a new path; compare `annotate list` `quads` with what you sent. Never highlight every match of a repeated quote as the user's selection.

## 6. Academic transcripts

```bash
pdf-goat --agent transcript read "$TRANSCRIPT" --conferred 2026-06-15
pdf-goat --agent transcript resolve --root "$TRANSCRIPTS" --glob "transcript*.pdf"
```

- `freshness.verdict`: `current`, `stale_before_conferral`, `stale_missing_terms`, `unknown_issue_date`, `not_checked`; report `freshness.reason` too. The filename is never evidence.
- `resolve` ranks PDFs in one directory (not recursive) by printed issue date.
