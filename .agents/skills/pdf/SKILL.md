---
name: pdf
description: "PDF jobs with pdf-goat (CLI `pdf-goat --agent ...` or MCP capabilities/run/render): read, search, cite page+rect; fill forms; sign paper forms; certificate-sign (PKCS#12, timestamp, LTV, certify) and verify; redact; OCR to PDF/A; compare; organize pages; create from Markdown/HTML/images; metadata, bookmarks, links, attachments, accessibility, encryption, size; Office conversion; read, edit, create, and print Word, Excel, PowerPoint (also OpenDocument and RTF to PDF)."
hide: true
---

# PDF work with pdf-goat

`pdf-goat` does every PDF step. Each workflow's reference (end of file) has exact commands and fields to check.

## Calling it

```bash
pdf-goat --agent capabilities
pdf-goat --agent capabilities edit
pdf-goat --agent info "$IN"
```

- One JSON object back: `ok`, `inputs`, `outputs` (every file written), command fields; failure is exit 1 with `error` (report as written).
- `--plain` instead of `--agent` prints only the text a person reads (`text F --plain`, `convert markdown F --plain`): never pipe JSON through jq or Python to strip it.
- `capabilities <family or command>` (also two words: `capabilities convert ocr`) gives `schemas` with every argument: read it before an unfamiliar command. `pdf-goat --agent jobs` shows recent runs (the last 20; raise `--limit` to see as many as you need).

MCP (`pdf-goat-mcp`; omp `xd://mcp__pdf_goat_capabilities`, `_run`, `_render`):

```mcp
capabilities {"selector": "edit"}
run {"command": "search", "args": ["$IN", "1,200 USD"]}
render {"file": "$IN", "page": 1, "dpi": 144, "clip": "50,180,420,215", "marks": ["139.9,191.9,193.3,204.8"]}
```

- `run`: `command` is the command path, `args` the rest of the CLI line, one token each. First 4 images come back inline. MCP has no private password pipe.

## Ground rules

- Absolute paths. Never overwrite an input: chain new `-o` files (`step1.pdf`, `step2.pdf`). `redact`, `annotate … --quad` and `security encrypt|decrypt|permissions` refuse an existing `-o`.
- Pages 1-based, ranges `2-5,9`, open `40-`; `get links` `target_page` is 0-based.
- Coordinates: points, crop-box top-left, y down, rotation ignored (search frame). `search`, `get text-blocks`, `form list`, `annotate list`, `get links` report it; `--at`, `--rect`, `--mark` and annotate positions take it.
- `render --clip` is in the displayed (rotated) page. On a rotated page drop `--clip` and use `--mark`, or convert with unrotated W, H: 90 → `H-y1,x0,H-y0,x1`; 180 → `W-x1,H-y1,W-x0,H-y0`; 270 → `y0,W-x1,y1,W-x0`.
- `pages crop --box`: top-left from the media box; `pages boxes --rect`: bottom-left PDF space; `compare visual` `bbox`: pixels at `--dpi`.
- Matching: `search` and `annotate … --find` literal, case-insensitive (`search` also `--case`, `--word`, `--regex`; each hit has its line's `text`); `edit text --find` literal, case-sensitive (`replacements: 0` = no match); `redact --find`, `text --mask`, `compare text --mask` regex. A space matches any whitespace run, line breaks included.
- Only pdf-goat touches PDF bytes: no PyMuPDF, pypdf, pdfplumber, poppler, qpdf, Ghostscript, Tesseract, `sips`, pdf-lib. If it cannot do a step, stop and name the gap. Models may read its text or renders, never the PDF; private material leaves the machine only with the user's approval.
- Fill and edit first, certificate-sign last.
- .p12 password via `--password-env VAR`; encryption passwords via private `--password-fd`/`--owner-fd`/`--user-fd` pipes, never argv or env. Never print a password.
- Visual questions (charts, scans, dense tables): locate candidate pages (`render --sheet`, `inspect`, `get bookmarks`, `search`), render whole pages and look, then re-render hard regions at higher dpi with `--clip`. No OCR needed. Image-only evidence is cited as page plus marked region, never as a quote.

## Command map

F is a PDF, R a page range, `…` a rect `x0,y0,x1,y1`. Every command that writes takes `-o` (a directory for `render`, `split`, `compare visual`, `convert tables`, `get images`, `get attachments`).

- Look: `info F` · `inspect F [--start-page N --limit N]` · `preflight F` · `count F` · `render F [--pages R --dpi N --format png|jpg|ppm --clip … --mark …]` · `render F --sheet N [--pages R]` (one image, N pages across: scan a document by eye first)
- Read: `text F [--layout --mask RE]` · `convert markdown F [--pages R]` (headings, tables, columns in order: best for reading whole documents) · `search F QUERY [--pages R --first --limit N --regex --word --case --meaning]` · `get text-blocks F [--pages R --max-blocks N --start-block N]` · `transcript read F [--conferred DATE]` · `transcript resolve --root DIR [--glob PAT]`
- Inside: `get fonts F` · `get images F` · `get object F catalog|trailer|page:N|NUM [--max-bytes N]` · `get attachments F` · `get bookmarks F` · `get links F`
- Organize: `merge FILES…` · `split F [--every N]` · `extract F --pages R` · `delete F --pages R` · `reorder F --order 3,1,2` · `rotate F --deg 90 [--pages R]`
- Pages: `pages blank F [--at N --count N]` · `pages duplicate F --pages R` · `pages insert F --source G [--at N]` · `pages replace F --source G --pages R` · `pages scale F --factor X` · `pages nup F --n 2|4` · `pages booklet F` · `pages crop F --box … [--pages R]` · `pages boxes F --box media|crop|trim|bleed --rect … [--pages R]` · `pages flatten F`
- Stamp: `pages header F --text T [--align --size --color]` · `pages footer F --text T` (`{page}`, `{pages}`) · `pages numbers F [--format T --start N --align --size]` · `pages bates F [--prefix P --start N --digits N --size N]` · `watermark F [--text T --size N --opacity X --angle N]` · `overlay F STAMP`
- Write: `edit add-text F --text T (--at x,y | --fit --rect …) [--page N | --pages R, --font --face --size --width --align --rotate --opacity --color]` · `edit add-image F --image PNG|JPG --rect … [--stretch --rotate --opacity --page --pages]` · `edit text F --find T --replace T`
- Annotate: `annotate highlight|underline|strikeout F --find T [--pages R --color C]` · `annotate note F --page N --at x,y --text T` · `annotate textbox F --rect … --text T [--size --color --fill]` · `annotate rect|circle F --rect … [--color --fill --width]` · `annotate line|arrow F --start x,y --end x,y` · `annotate ink F --points "x,y;x,y" [--color --width]` · `annotate polygon F --points …` · `annotate stamp F --rect … [--stamp 0-13]` · `annotate callout F --rect … --target x,y --text T` · `annotate area-highlight F --rect … [--opacity X]` · `annotate list F` · `annotate flatten F` · `annotate delete F [--type T --pages R]`
- Exact markup: `annotate highlight|underline|strikeout F --quad PAGE:ULX,ULY,URX,URY,LLX,LLY,LRX,LRY --if-sha256 SHA` (repeat `--quad` for every selected range).
- Forms: `form list F` · `form fill F --data JSON [--flatten]` · `form export F --format json|xfdf|fdf` · `form import F --data FILE [--flatten]` · `form create-text F --name N --page N --rect …` · `form create-checkbox F --name N --rect …`
- Protect: `redact F (--find RE | --region PAGE:X0,Y0,X1,Y1 --if-sha256 SHA) [--dry-run]` · `security sanitize F` · `security encrypt F --password-fd FD [--owner-fd FD]` · `security decrypt F --password-fd FD` · `security permissions F --owner-fd FD [--user-fd FD --no-print --no-copy --no-modify]`
- Sign: `security sign F [--p12 FILE --password-env VAR --pss --field N --page N --rect … --appearance-text T --appearance-image IMG --name N --reason T --tsa URL --ltv --timeout N --certify 1|2|3]` · `security verify F [--trust PEM --online --timeout N]`
- Properties: `meta get F` · `meta set F --set key=value` · `meta strip F` · `bookmarks set F --data JSON` · `bookmarks clear F` · `links add F --page N --rect … (--uri URL | --goto N)` · `links remove F [--pages R --external-only]` · `attach F FILE` · `detach F (--name N | --all)` · `accessibility check F` · `accessibility set F [--title T --lang L]`
- Create: `from-md FILE [--css CSS]` · `from-html FILE` · `from-images IMAGES…`
- Convert: `convert ocr F [--force]` · `convert pdfa F` · `convert html F` · `convert tables F` · `convert docx F` · `convert xlsx F` · `convert pptx F [--dpi N]` · `convert audio F [--voice V]` · `convert from-office DOCX|XLSX|PPTX|ODT|ODS|ODP|RTF`
- Compare: `compare text F OTHERS… [--context N --max-lines N --mask RE]` · `compare visual F OTHER [--dpi N]` · `compare structure F OTHER`
- Size: `optimize reduce F [--preset screen|ebook|printer|prepress]` · `compress F [--level /screen|/ebook|/printer|/prepress]` · `repair F`
- Office: `office export FILE -o PDF` · `office read FILE [--select PART]` · `office edit FILE --ops JSON|@FILE|- -o OUT` · `office create --kind docx|xlsx|pptx --ops JSON -o OUT`
- Tooling: `capabilities [SELECTOR]` · `jobs [--limit N]` · `setup status` · `setup meaning [--force]`

## Verify before you report

Locate the target (`search`, `get text-blocks`, `form list`, `inspect`), render it with `--mark` and look before and after the change; read back with a different command than the one that wrote; report output path, page and rect per change, and what you checked.

| Change | Check | Read back with |
|---|---|---|
| text or image placed | `bbox`, `font`, `size` | `search` inside `bbox`; render `--mark` |
| form filled | `unknown_fields` empty | `form list` `value`, `checked` |
| form flattened | `flattened: true` | `form list` `field_count` 0; `search` |
| redaction | `regions`, `removed` | `search` count 0, `text`, render |
| certificate signature | `signer`, `self_signed`, `pades_level`, `timestamp` | `security verify` |
| pages moved | `merged_pages`, `order`, `deleted_pages`, `rotated_pages` | `info`, `text`, `inspect` |
| OCR | `standard`, `warnings` | `info` `has_text`, `search` a visible word |
| metadata, outline, links | `count`, `removed` | `meta get`, `get bookmarks`, `get links` |
| encryption | `algorithm` | `info` fails without password |
| size | `saved_bytes` | `info`, render one page |

## Limits

- Judge renders for position and legibility, never pixel fidelity.
- `edit text` replaces simple runs only, no reflow; `replacements: 0` with `ok: true` means nothing changed.
- `convert pdfa` / `convert ocr` PDF/A output is never validated (`conformance_validated: false`): say so.
- `accessibility set` builds no tag tree.
- `security verify`: report `pades_level`, `chain_trusted`, `trust_error`, `revocation`, `modified` as returned, never "valid signature". Without `--p12`, `security sign` uses a self-signed demo identity: tests only.
- `security sanitize` keeps title and author: also `meta strip`.
- `redact --find` needs text: OCR scans first, or use `--region`. `convert tables` finds ruled tables only.
- Encrypted input: `info`, `text`, `inspect` fail until `security decrypt`; `preflight` reports `needs_password`.
- Office: `office edit` changes .docx, .xlsx, .pptx only; OpenDocument and RTF are exported and read. Check `warnings` after `office export`: it names what the PDF leaves out.
- Helpers: `convert audio` uses `say`; `search --meaning` needs `setup meaning` once; `convert ocr` needs macOS.

## References

- `references/review-and-cite.md`: read, search, cite, review markup, transcripts
- `references/fill-form.md`: forms with fields; adding fields
- `references/sign-paper-form.md`: forms without fields: name, check, script signature, image or ink
- `references/certificate-signing.md`: PKCS#12, timestamp, LTV, certify, verify
- `references/redact.md`: redact and prove it
- `references/ocr.md`: scan to searchable PDF/A
- `references/compare.md`: text, visual, structure
- `references/organize-pages.md`: merge, split, reorder, rotate, impose, stamp, number
- `references/create-pdfs.md`: Markdown, HTML, images to PDF
- `references/document-properties.md`: metadata, outline, links, attachments, accessibility, encryption, size
- `references/office.md`: Word, Excel, PowerPoint: convert, export, read, edit, create
