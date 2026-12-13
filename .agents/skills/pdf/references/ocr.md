# OCR a scan to a searchable PDF/A

`IN` the scan, `W` an empty work dir. macOS Vision only, up to ~15 s a page: run long scans in the background. A visual question needs no OCR: render and look.

## 1. Confirm it needs OCR

```bash
pdf-goat --agent info "$IN"
```

- `has_text: false`: no text layer. An existing layer is redone only with `--force`.

## 2. OCR

```bash
pdf-goat --agent convert ocr "$IN" -o "$W/searchable.pdf"
```

- `standard` `PDF/A-2u` (or `2b`, or null with a warning), not validated: say so.
- A warning that ends in a command (`pdf-goat --agent convert ocr … -o …-2.pdf`): macOS compiled the recognizer wrongly while it read, so lines may be missing. Run exactly that command: it reads the scan again into a new file, since pdf-goat never writes over one, and its output is the one to check below. Repeat with the command each new warning names while the text changes; when two runs in a row miss the same lines, report those pages. A warning that a file was moved aside alone is a repair; that run's text is good.

## 3. Check the text layer

```bash
pdf-goat --agent info "$W/searchable.pdf"
pdf-goat --agent text "$W/searchable.pdf"
pdf-goat --agent search "$W/searchable.pdf" "Revenue grew"
pdf-goat --agent render "$W/searchable.pdf" --pages 1 --dpi 144 --clip 50,95,450,135 --mark 141.8,110.5,218.1,124.2 -o "$W/look"
```

- Compare `text` with a render; quote misreads (currency signs, lone digits are common) instead of fixing them silently. The marked search rect must sit on the printed words.
