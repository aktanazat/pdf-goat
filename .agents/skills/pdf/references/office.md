# Word, Excel, PowerPoint, HTML, tables, audio

`IN` a PDF, `W` an empty work dir. Helpers are listed under SKILL.md limits; a missing one fails naming it.

```bash
pdf-goat --agent convert docx "$IN" -o "$W/report.docx"
pdf-goat --agent convert xlsx "$IN" -o "$W/report.xlsx"
pdf-goat --agent convert pptx "$IN" -o "$W/report.pptx"
pdf-goat --agent convert html "$IN" -o "$W/report.html"
pdf-goat --agent convert tables "$IN" -o "$W/tables"
pdf-goat --agent convert audio "$IN" -o "$W/report.aiff"
```

- `convert tables` writes `p<page>_t<n>.csv` per ruled table; unruled tables are missed. Open outputs to check.
- `convert xlsx` writes one sheet per page with tables. A cell longer than Excel's 32,767 characters keeps its first 32,767; `warnings` names it (`page2!B4 holds 40039 characters, ...`), and the sheet `full text` holds all of it in parts of 32,767, one row each.

## Office documents

pdf-goat reads, edits, creates, and prints Office documents itself; no office suite is involved. `office export` and `convert from-office` (the same, writing beside the input when `-o` is left out) print .docx, .xlsx, .pptx (and their macro and template forms, such as .xlsm), .odt, .ods, .odp, and .rtf files to PDF. `warnings` names what the PDF leaves out, such as a chart kind it does not draw or a deck's speaker notes; empty means everything was drawn.

```bash
pdf-goat --agent convert from-office "$W/report.docx" -o "$W/report-back.pdf"
pdf-goat --agent compare text "$IN" "$W/report-back.pdf"
```

`office read` prints a document as JSON with an address on every part: `body/N` blocks, table cells `body/N/rR/cC`, `headerN`, `footnoteN`, `commentN` (Word; a paragraph's `text_boxes` holds the words of the text boxes it anchors, and a cell's `text` is its own paragraphs, a table inside it read under `blocks`); sheets with cells, values, formulas, and formats (Excel); slides with shapes and notes (PowerPoint). `--select` narrows it: `body/3`, `body/2..6`, `styles`, `comments`; `Sheet1` or `Sheet1!A1:D20`; `slide2` or `slide2..4`.

`office edit FILE --ops JSON -o OUT` applies a list of operations to a .docx, .xlsx, or .pptx and writes a new file; `office create --kind docx|xlsx|pptx --ops JSON -o OUT` starts from an empty document. `--ops` takes the JSON, `@FILE`, or `-` for standard input. Each operation is checked before anything is written: one that fails writes nothing and names the operation. Parts no operation touches are copied byte for byte. A file with macros (.docm, .xlsm, .pptm) is read and exported but not edited. Editing a digitally signed document removes its signatures, which no longer match it, and `warnings` says so.

```bash
pdf-goat --agent office create --kind docx --ops '[{"op": "insert_paragraph", "text": "Board minutes 2026-09-30", "style": "Heading1"}, {"op": "insert_paragraph", "text": "Motion carried."}]' -o "$W/letter.docx"
pdf-goat --agent office edit "$W/letter.docx" --ops '[{"op": "replace_text", "find": "Motion carried.", "replace": "Motion carried 5 to 2."}]' -o "$W/letter-final.docx"
pdf-goat --agent office read "$W/letter-final.docx" --select body/1
pdf-goat --agent office export "$W/letter-final.docx" -o "$W/letter.pdf"
pdf-goat --agent text "$W/letter.pdf"
```

Changing a cell recalculates every formula that depends on it, through defined names too; shared formulas are computed for each of their cells and array formulas over their whole ranges, and chart caches that show changed cells are refreshed. Numbers compare and round on the 15 digits Excel keeps, half away from zero, in formulas and in shown text alike; no cell is given a number that is not finite (`#NUM!` instead). A formula pdf-goat cannot evaluate (a function it lacks, a table reference, an external link) or whose reads it cannot follow (INDIRECT, OFFSET) loses its stored value, the workbook is marked to recalculate when opened, and `warnings` lists the cells.

```bash
pdf-goat --agent office create --kind xlsx --ops '[{"op": "set_range", "start": "A1", "values": [["Item", "Amount"], ["Rent", 1200], ["Power", 250], ["Total", null]]}, {"op": "set", "cell": "B4", "formula": "SUM(B2:B3)"}, {"op": "format", "range": "B2:B4", "number_format": "$#,##0.00"}]' -o "$W/budget.xlsx"
pdf-goat --agent office edit "$W/budget.xlsx" --ops '[{"op": "set", "cell": "B3", "value": 300}]' -o "$W/budget-2.xlsx"
pdf-goat --agent office read "$W/budget-2.xlsx" --select 'Sheet1!B4'
pdf-goat --agent office create --kind pptx --ops '[{"op": "add_slide", "layout": "Title Slide", "title": "Quarterly review", "subtitle": "September 2026"}, {"op": "add_slide", "title": "Results", "body": ["Revenue up 12%", "Costs flat"]}, {"op": "set_notes", "slide": 2, "text": "Mention the new office."}]' -o "$W/deck.pptx"
pdf-goat --agent office export "$W/deck.pptx" -o "$W/deck.pdf"
```

### Operations

Fields in brackets are optional. Sizes and positions are in points; colors are `RRGGBB`.

Word (`at` is an address from `office read`; `position` is `before` or `after`, default `after`):
- `replace_text` find, replace, [all, match_case, at]: finds text across runs and formatting.
- `set_text` at, text: a paragraph's or table cell's whole text.
- `insert_paragraph` text, [at, position, style, align, bold, italic, underline, strike, size, color, font, highlight]: a blank line in `text` starts another paragraph; without `at`, at the end.
- `insert_page_break` [at, position]; `insert_table` rows, [at, position, style, header, widths]; `set_cell` at, row, column, text.
- `insert_image` path, [at, position, width, height, description]: PNG, JPEG, GIF, BMP, or TIFF.
- `format` at, [style, align, bold, italic, underline, strike, size, color, font, highlight]; `delete` at.
- `set_header`, `set_footer` text, [kind: default, first, even; style]: `{PAGE}` and `{NUMPAGES}` become page fields.

Excel (`sheet` defaults to the first sheet; cells and ranges are A1 references):
- `set` cell, value or formula: a value is stored as given, text starting `=` too; a formula that is not one (`(A1+A2`, `SUM(A1`) is refused. `set_range` start, values (rows of values, read as typed into a cell: a string starting `=` is a formula, one starting `'` is the text after it). Writing part of an array formula is refused, as Excel refuses it; writing over a shared formula leaves its other cells their formulas. A new cell takes its row's format, else its column's.
- `format` range, [bold, italic, underline, size, color, font, fill, number_format, align, vertical, wrap, border].
- `merge`, `unmerge` range; `column_width` columns (`B` or `B:D`, up to XFD), width in characters; `row_height` rows (up to 1048576), height.
- `insert_rows`, `delete_rows`, `insert_columns`, `delete_columns` at, [count]: everything that names cells moves with them: cells, formulas (shared ones written out per cell), defined names and print areas, merges, links, panes and selections, conditional formats and validations with their formulas, auto filters and sorts, tables (columns inserted inside one become table columns), notes, pivot tables and their sources, drawings, and chart series. References to deleted cells become `#REF!` and `warnings` names the formulas; a change that would split an array formula, or delete a table's header row but not the table, is refused; anything left unmoved is named in `warnings`.
- `add_sheet` name, [at]; `rename_sheet` from, to (everything that names it follows); `delete_sheet` name. Names local to a sheet and the active tab keep their sheet when others are added or deleted before it.

PowerPoint (`slide` counts from 1; `shape` is a placeholder type such as `title`, `body`, `subTitle`, a shape id, or a shape name):
- `add_slide` [layout name, at, title, subtitle, body list]; `duplicate_slide` slide, [at] (the copy gets charts of its own and leaves the source's notes and comments); `delete_slide` slide (links to it from other slides, custom shows, and sections go with it); `move_slide` slide, to.
- `set_text` slide, shape, text or paragraphs, [size, bold, italic, color, font]; `replace_text` find, replace, [slide, match_case].
- `add_text_box` slide, text or paragraphs, [x, y, width, height, size, bold, italic, color, font, align, name]; `add_image` slide, path, [x, y, width, height, description]; `add_table` slide, rows, [x, y, width, height, header, size].
- `delete_shape` slide, shape; `set_notes` slide, text.

OpenDocument and RTF files are exported and read but not edited; export them to PDF, or rebuild the content with `office create`.
