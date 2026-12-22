# Agent protocol

Status: the standalone commands described as current are implemented, and so is
`pdf-goat-mcp`, the MCP adapter over them described under MCP mapping. The
nine-family live protocol, native CLI, the live MCP mapping, durable findings,
and live job model are target contracts for later milestones.

## Goal

An agent must be able to understand and change a PDF without driving pixels, guessing coordinates, rereading the whole file, or trusting a mutation merely because the command returned success.

The protocol is transport-independent. `PDFGoat.app`, the native `pdf-goat` CLI, and the MCP adapter use the same request and response types.

## Core terms

| Term | Meaning |
| --- | --- |
| Document ID | Durable workspace identity for one source PDF |
| Revision | Monotonic version of the current working copy |
| Page ID | Durable page identity that survives reorder |
| Object ID | Identity for an annotation, form widget, link, image, or other addressable object |
| Result set | Revision-bound collection returned by search or observation |
| Selection | Durable identity for one named page, object, text, or region set |
| Finding ID | Durable workspace identity for one evidence-linked finding |
| Job ID | Identity for long-running work |
| Operation ID | Identity for one attempted state-changing operation |
| Receipt | Structured record of an operation and its verified effect |

A page index is only a current display position. Commands mutate page IDs or a named selection.

## Control surface

The native `pdf-goat` CLI will have nine command families:

1. `capabilities` discloses available operations and their schemas.
2. `session` opens and closes app sessions and documents, lists and inspects them, and returns the document ID and open response.
3. `observe` reads document, page, object, selection, result-set, finding, and operation structure.
4. `search` finds text, regular expressions, annotations, fields, links, or saved findings.
5. `render` writes a page or region image with optional object overlays.
6. `change` validates or applies one transaction.
7. `job` starts, reports progress on, cancels, and resumes long work.
8. `verify` checks a completed operation through an independent read path.
9. `remember` saves a provenance-linked finding, bookmark, or named selection.

The current file-in file-out verbs remain standalone, keep their names and JSON
contracts, and do not require a running app. `capabilities` also works
standalone. In the target protocol, `session open` starts or contacts the app.
The remaining family commands target its returned session and document IDs. A
request cannot mix standalone file paths with live IDs.

The standalone and live command vocabularies remain distinct. The live protocol
uses canonical operation names such as `pages.reorder`,
`security.apply_redactions`, and `edit.replace_text`. A capability record gives
the equivalent standalone invocation when one exists.

Milestone 2 moves the current Rust command implementation behind the private
`pdf-goat-worker` name. The public `pdf-goat` command remains one native
executable.

## Progressive disclosure

The current standalone command uses `pdf-goat --agent capabilities` to return root arguments, top-level family names, standalone command names, a command count, the requested selector, and schemas. Schemas stay empty until a selector is supplied. `pdf-goat --agent capabilities pages` returns the `pages` family schema, and `pdf-goat --agent capabilities pages nup` one command's. The nine-family live protocol below is a later milestone.

The MCP adapter follows the same pattern. Over the standalone commands it exposes three tools, `capabilities`, `run`, and `render`, and serves the same capability listings as resources; over the live protocol it will expose the nine family tools. It does not register one tool for every annotation shape, conversion target, or page operation.

A capability record reports:

- Whether the capability is native or uses the out-of-process worker.
- Whether it is available in standalone mode, live-session mode, or both.
- Whether it is synchronous or job-based.
- Whether it changes the working copy.
- Whether it can invalidate a digital signature.
- Whether it requires a dry run.
- Its input, output, and error schema versions.

## Standalone verb results

Every standalone verb returns one JSON object per run. Five of them bound or reshape that object.

On unchanged files, `text`, `count`, `search`, and `compare text` read and fill a
disposable per-page cache. `text --layout` always runs live. `--no-cache` bypasses
both reads and writes.
`redact` never reads or writes the text cache; its hit finding always runs live.

`search` returns every hit on every page by default. `--first` stops at the first hit, `--limit N` stops after N hits, and `--pages RANGE` restricts the scan to a page range. `--first` is `--limit 1`; when both are given the last one wins. The result carries `truncated`, which is true only when a limit stopped the scan before the selected pages ran out. A caller that needs the full count runs the same query without a limit. Search and `redact --find` share one matcher: case-insensitive over the page's words, with ligature glyphs read as their letters, so `final` finds `ﬁnal`. `--word` matches whole words only, `--case` tells upper from lower case, and `--regex` reads the query as a regular expression over the page's words, which one whitespace character separates; `mode` is then `regex`. Without `--regex`, search escapes each whitespace-separated query token and joins them with whitespace, so a literal phrase can cross a line or block break. Each hit is the box of the words the match touches on one line, not the matched glyphs: a phrase that wraps gives one hit per line, and a word the pattern matches twice gives one hit. A hit's `text` is the whole line it is on.

A search reads the page count from the text cache, so a damaged count shortens
the hit list, and a limit moves `truncated` in either direction. A count above
the real one reports `truncated` true where a full read reports false. A count
below it, left consistent with the pages a `--pages` run primed, reports
`truncated` false on a limited search a full read would call incomplete, and
an unlimited search over the same store also reports false with a short hit
list. Hits and their page numbers come from real pages either way.
`--no-cache` reads the file.

`search --meaning QUERY` ranks passages instead of matching characters, so a query can use words the page does not. Without `--meaning` nothing about search changes. The unit is the text block the extractor already produces: a hit carries `page`, `block`, `rect`, `text`, and `score`. Its rectangle agrees with the block rectangle `get text-blocks` reports within the word-cache rounding described below.

Every passage on the selected pages is scored and returned in score order. There is no score cutoff, so weak or negative scores still appear. `candidates` reports how many passages were ranked. A document that never discusses the query still returns a first hit. The score measures model similarity, not match confidence, and rank only compares the passages in this document.

`--limit N` and `--first` keep the best N and set `truncated`; `candidates` still reports the full number ranked. `--pages` and `--no-cache` behave as they do for literal search. Both modes fill the same cached words, so asking one document both ways extracts it once. Every search result carries `mode`: `literal`, `regex`, or `meaning`. A meaning result also carries `model` with the model id, the pinned revision, and the vector width.

Meaning search never reaches the network and never truncates a passage. Upstream Model2Vec inference stops at 512 tokens by default; a passage longer than that is embedded whole here, so a dense page contributes its last paragraph as well as its first. The model has to be on disk first: `setup meaning` downloads the pinned revision, checks every file against a recorded size and SHA-256, and writes progress to stderr; `setup status` reports what is installed. A search with the model absent, or with the optional dependencies absent, fails with the command or the install line that fixes it.

### Markdown and contact sheets

`convert markdown FILE [--pages RANGE] [-o OUTPUT]` returns the text in
`markdown`, or writes it to `OUTPUT`. `<!-- page N -->` stands before each page.
Columns are read one after the other when lines on both sides fill them; labels
beside their values are read row by row. Headings are lines larger than the body
text, and lines set wholly in bold or, after a section number, italics. Only ruled
grids become tables. Text that does not run across the page comes last on its
page. `repeated_lines_left_out` counts the lines more than two pages repeat at
their top or bottom edge, numbers aside, which the Markdown leaves out;
`pages_without_text` lists pages that need `convert ocr`. Pictures are not
written.

`render FILE --sheet N` writes one image with the selected pages `N` across, at
50 dpi unless `--dpi` is given, and returns `cells`: each `{page, rect}` with the
rectangle in the image's pixels. `--clip` and `--mark` do not combine with it.

### Usage errors

A command line that does not parse exits 1 without a ledger row. `error` names an
unknown option (`text takes no --pgaes; did you mean --pages?`), lists what the
command takes, and for an unknown command names the one probably meant
(`no such command; did you mean convert ocr?`). An extra argument or an option's
value is never repeated, because it may be a password after a mistyped option.
`--agent` and `--plain` may stand anywhere before a `--`; `--plain` writes the text
a terminal shows instead of JSON.

### Standalone source-bound removal and markup

`redact FILE --region PAGE:X0,Y0,X1,Y1 --if-sha256 SHA [-o OUTPUT]`
removes actual content in an explicit region. `--region` is repeatable across
pages; it cannot be combined with `--find`. Page numbers are one-based positions
in the exact input bytes, not durable live page IDs. The full SHA-256 is required
for regions and checked against the bytes loaded by this invocation. Coordinates
use the unrotated crop-local frame below, including `/UserUnit`. Invalid, reversed,
empty, nonfinite, or out-of-page regions fail rather than being clipped.

On a scan, `redact --find` covers the printed word, not only where the scan's text says
it is. Where the text of a match is invisible, or an image that lets nothing through lies
over it, the page is rendered and the box grows to the letters printed about it: by up to
0.6 of the line's height above and below, 0.3 before and after. `rect` in `regions` is
the grown box, and images and paths are cut by it; text and annotations are cut by the
box of the matched text, so the lines beside keep their words, and other text under the
grown part stays in the file. The box never shrinks. Where the text stands on two printed
lines, the one with a space where the text starts and ends is taken. The box can cover
part of the lines beside, most where letters, a frame or a pen stroke join them.

`warnings` lists the boxes, as `--region` takes them, that may miss their word: no print
is there, it is too faint or much taller than the text, it goes on past what a box grows,
the text is squeezed to less than its letters take, another line fits about as well, or
the page could not be rendered. Look at each. Three cases go unnoticed: text half a line or
more away from its print, which stands on another line; a word on a dirty scan too faint
to tell from the paper, under a dark line the text also stands on; and text over a scan
that is not invisible but white.

`redact --dry-run` runs the whole rewrite and its checks in memory and returns
what the run would write, without writing a candidate, and refuses a destination
the run would refuse: every selected
`{page, rect, removed}`, the totals in `removed` (`glyphs`, `images`, `paths`,
`annotations`, `widgets`), each annotation it would delete as
`{page, type, rect, object, reason, parent}` (`reason` is `region`, `reply` or
`popup`; `parent` is the deleted annotation a reply or popup belongs to), the
source digest, and the affected full field names. A region that removed nothing
is named in `warnings`. `redact` refuses a document with XFA form data, with
`--find` or `--region`. It also refuses, writing nothing, when part of what a page
draws cannot be read whole: a damaged image, font, pattern, shading, soft mask or
Type 3 glyph procedure, or content nested deeper than the stack or larger than
the memory available holds, because what that part draws cannot be checked
against the regions. A damaged image, which fills the square its transform
places, and a damaged shading painted with `sh`, which fills the clip, are
refused only when that area meets a region; elsewhere they stay as they are.
`--find` refuses the same way when a page shows text in a font or Type 3 glyph
procedure it cannot read, since then not every match can be found; an image it
cannot read holds no words and does not stop it.
Region removal uses the glyph, image-sample, path, hidden-content, soft-mask and
nested form rewriter; it is not a black-overlay substitute. The glyphs removed
between two kept ones leave one displacement or move, written in the units in
force where the kept text resumes, across font, size and scaling changes and with
the kerns between them folded in, never their own widths. A Type 3 glyph goes when
its procedure paints inside a region. Paths are cut at a region's edges: a fill
loses the region's area (a fill that only surrounds a region keeps its outline
and takes the region as a hole), a clip loses the outline it draws inside a
region (a clip that only surrounds one is left as it is), a stroke loses its
centreline wherever the stroke's width, caps and joins reach into the region,
measured along each axis of the page, and a dashed stroke keeps its dashes where
they were. Cutting around many regions costs about one rectangle each. Alternate
and replacement text (`/Alt`, `/ActualText`, `/E`) of marked content and
structure elements that lose content goes with it; optional content keeps its
layer, a property list stripped of that text being stored under a new name. The
page's `/Thumb` is dropped.
Fonts lose what they record about glyphs only the removed text used. Use is read
the way a viewer can show the document, with every appearance state of every
annotation whatever its flags; only pages that can reach a font that lost glyphs
are read, and a page among them that cannot be read fails the command, named. A
font written directly in a resource dictionary is first given an object of its
own. A font whose glyph numbering is a record of use (a subset, tagged `ABCDEF+`,
or a program holding only shown glyphs and the glyphs they are built from, or a
Type 3 font whose procedures are all shown) is renumbered: its program is rebuilt
around the glyphs still shown and the glyphs they are built from, numbered in an
order that depends only on what they are, with no outline, name, subroutine,
metric or bounding box left from the others; its codes become 1, 2, … in the same
order (a simple font's code 32 stays 32 where word spacing applies to it, and a
Type 0 font's codes become two-byte Identity CIDs), every show operation that uses
it is rewritten to them, and its ToUnicode, `/W`, `/W2`, `/Widths`, `/FirstChar`,
`/LastChar`, `/Differences`, `/CharSet`, `/CIDSet`, `/CIDToGIDMap` and subset tag
are written anew for exactly those codes; a CID-keyed CFF program counts only the
CIDs it now has. A Type 3 font keeps in its `/Resources` only the images, fonts,
patterns, shadings and graphics states its remaining procedures name. A font shown where its codes cannot be
rewritten (by an operation that shows another font elsewhere), whose CMap gives
code 32 one byte, or whose program cannot be rebuilt keeps its numbering, and the
receipt warns: it loses ToUnicode entries, widths, names, CIDSet bits and the
glyphs only the removed text used, emptied in place. A font without an embedded
program keeps the codes its encoding gives, which a viewer needs to find its
glyphs, losing the same records, and the receipt names it too. A record several fonts share keeps what any of
them still shows. Fonts that share an embedded program and read codes the same way
(the copies of one font dictionary a producer writes per page) lose from each of
their records what the program lost, though only one of them showed the removed
text. A table that also covers glyphs the document never showed, such
as a full font program or the `/Widths` array of a font that is not a subset,
filled for every code, is left whole, so the removed glyphs leave no gap to read
in it (a subset's tables record the glyphs it was cut for, and lose the removed
ones); so are the fonts of an
interactive form's default resources. Every glyph the document still shows is
then checked to keep its outline and place, or nothing is written: from the one
reading of the pages, each code they showed must draw the same outline (a Type 3
glyph, the same procedure) and move the pen as far in its font as rewritten, and
each show operation of a renumbered font must hold the new codes in order, so no
page is read a second time.
Annotations are selected where a viewer draws them, from their resolved `/Rect`,
flags, page rotation and appearance; they are removed with their popups and
replies. A widget a region touches is deleted, appearance, icon, caption and
options included, and detached from its field; the value it shares with the
field's widgets elsewhere is cleared there. `--find` instead clears matched text
and combo box values at every widget with the same full name. A tiling pattern
that draws text or images, or a function-based or mesh shading, is removed when
a region covers it and fails the command when it lies partly inside one, and so
does content painted through a soft mask the rewrite cannot read (invisible text,
`3 Tr`, paints nothing through one). The
serialized candidate is reopened and read as a viewer shows it, annotations and
hidden content included: if a glyph, image sample, annotation, fill, stroke or
path clip, or (for `--region`) widget, other than the appended black boxes still
shows inside a selected rectangle, nothing is written. Paths are held to the
rectangle's edges within 0.01 pt, the precision content is written at.
An image that is cut is stored about as closely as it came. A gray or RGB JPEG is coded
again by its own tables, or by them halved or quartered where that is what a clean cut
takes. A JPEG 2000 image that rounds becomes the coarsest JPEG within 1.4 levels of 255
of it, or one of quality 95, and so does a JPEG in CMYK or in colours that are not its
own numbers. A two-level image or mask takes the smaller of a fax code
and deflated bits; any other image is kept to the last bit. Colour that a mask hides,
the mask itself being cut first, is evened out. In such a JPEG the 8 by 8 blocks wholly
inside a rectangle must read back pure white, and some rectangle on the image must hold
one; a sample in a block across an edge may be 64 levels of 255 from white, spread from
beside the region. An image that cannot meet this is stored to the last bit.
A scan that was a JPEG or a rounding JPEG 2000 image had already spread what stood in a
region a little beyond it when it was made: up to 8 of its samples for a JPEG, 16 where
its colour is stored at half size, further and fainter for JPEG 2000. That blur is
outside the rectangle and stays. Where it matters, select the region with that margin.
This does
not sanitize unselected content, metadata, bookmarks or attachments. A successful
command alone is not the full redaction proof: independently inspect extraction,
decoded objects and images, rendered pixels, and re-OCR the affected pages before
disclosing the result.

`annotate highlight|underline|strikeout FILE --quad PAGE:ULX,ULY,URX,URY,LLX,LLY,LRX,LRY
--if-sha256 SHA [-o OUTPUT]` marks exact selected ranges without searching for the
same words elsewhere. Repeat `--quad` for every range, including ranges on other
pages. The points must be a nonempty convex quad in the same canonical frame.
`--find` and `--pages` are mutually exclusive with exact quads. The host retains
its original page-occurrence IDs, UTF-16 ranges and full quote; it supplies actual
selection geometry rather than assuming the native and Rust text indexes agree.
The receipt lists all input quads, and `annotate list` independently reads each
annotation's actual persisted `quads` in canonical coordinates.

Redaction and exact-quad markup reopen the serialized candidate before publishing.
They refuse an existing destination, including source aliases and symlinks, and
create the new file readable only by its owner (mode 0600), as the security
commands below do. The candidate is written to a private temporary file beside
the destination, `.pdf-goat.PID.TOKEN.part` (TOKEN sixteen random hex digits),
and flushed to disk, then given the
destination's name by a rename that refuses an existing one, or by a hard link
where the volume has no such rename. The destination's own name is never
resolved, so a dangling symlink there is refused rather than followed, and a
write cut short leaves nothing at the destination: the same command can run again.
A volume with neither, such as exFAT, has the destination's name taken by an
empty file the write creates (only if nothing is there), then the finished
candidate renamed over it, so no partial file ever has the destination's name;
the result warns that a run killed outright between the two steps leaves that
empty file. A volume that cannot rename at all takes the candidate at that name
directly, and warns that a write cut short there would leave a partial file.
Each write records the name of each file it makes in a journal under the state
directory (`writes/`, held locked while it runs) before creating it, and creates
it only if nothing has that name. A run stopped by a hangup, interrupt (Ctrl-C),
quit, termination, CPU-time or file-size signal removes them, for every write
running at that moment, such as the pages `render` writes at once. The next
command, whatever it is, removes what a run killed outright left: its temporary
files, whose random names no other file has, and an empty file holding a
destination's name while it is still empty, so the same command can run again.
`convert audio` passes the text to `say` through a pipe, so no file holds it.
Names, not inodes, identify the files, because exFAT gives a file a new inode when
it is written. A journal an earlier version wrote names files by device and inode;
such a file is removed only while it is still that file. Nothing else is ever
removed: a file that only looks like a temporary file is the user's. On APFS,
`security decrypt` writes the decrypted pages to a temporary file it unlinks as
soon as it is made, then clones the finished file to the destination's name, so no
kill leaves decrypted pages behind under any name. HFS+ and exFAT cannot name a
file that has no name, so there the next command removes them instead.

A run over pages that takes longer than two seconds says how far it has come on
stderr, `pdf-goat: 3 of 40 pages done after 12 s`, every five seconds until it ends,
however long one page takes: `render`, text extraction and `convert ocr` among
them. Each network request `security sign` and `security verify --online` make
(time-stamps, certificate chains, revocation answers) is named on stderr as it
starts, `pdf-goat: fetching URL` or `pdf-goat: asking URL`. A certificate chain
that comes back to a certificate already on it (the same subject, issuer and key,
whatever its serial number) stops there: verification reports `the chain of NAME
loops back to NAME`, and `--ltv` fails saying so.
Page deletion continues to use `delete --pages`; it removes pages from the page
tree and garbage-collects the rewrite, and refuses removal of every page. Page
organization is not a promise to remove all copies of sensitive data from
document metadata or form structures.

### Standalone encryption credentials

`security encrypt` and `security decrypt` require `--password-fd FD`.
Encryption optionally takes a distinct `--owner-fd FD`; without it the user
password also serves as the owner password. `security permissions` requires
`--owner-fd FD` and optionally takes a distinct `--user-fd FD`. Its absent user
password remains empty. An explicitly empty owner or encryption user password
is refused. The former password-value flags are removed, not accepted as aliases:
these three commands take a long flag only as typed in full, so `--password 3` is
not read as `--password-fd 3`. `security sign` does the same, so `--password X`
is not read as `--password-env X`, and its error does not repeat the variable name.

The host supplies a private inherited pipe/socket and closes its writer after
the raw password bytes. The descriptor number, not the password, goes on argv.
Input is read through EOF and is not trimmed. The PDF algorithm's existing
password normalization still applies: AES-256 applies SASLprep and uses the first
127 bytes of the result; a prohibited control character such as a newline is
rejected, not silently removed, and the error names no character of the password.
Files, terminals, stdout/stderr and invalid descriptors are refused. Transport and
save-option credential buffers, and every copy the security handler makes while
preparing and hashing a password, are zeroized after use; what remains is the
words a hash's compression step holds on the stack while it runs. Neither environment variables nor returned or
ledgered objects carry the credential. Certificate-signing transport is separate
and unchanged by this contract.

Each security candidate is reopened and authenticated with the supplied user and
owner credentials; encryption/permission bits, page count and geometry are checked
before a new destination is created. Decryption likewise reopens without encryption.
The ordinary MCP `run` adapter does not provide a private credential descriptor;
callers must use an existing host-owned private pipe, not put passwords in MCP args.

### Office commands

pdf-goat reads, edits, creates, and prints Office documents in its own process
on macOS and Linux; nothing else is installed or started.

`office export FILE -o OUTPUT` prints a .docx, .xlsx, .pptx, .odt, .ods, .odp,
or .rtf file to PDF and returns `format` (the input's kind), `pages`, and
`warnings`, the things the PDF leaves out (a chart kind it does not draw, an
embedded object without a preview picture); an empty list means everything was
drawn. `convert from-office FILE [-o OUTPUT]` is the same export, writing
`FILE.pdf` beside the input when `-o` is left out.

`office read FILE [--select PART]` returns `format` and `document`: Word
blocks with runs, tables, sections, headers, footers, notes, comments, and
styles; sheets with cells (value, displayed text, formula, format), merges,
column widths, and print settings; slides with shapes, text, tables, pictures,
and notes. Every part carries the address `office edit` takes (`at`, a cell
reference, a slide number). `--select` returns one part: `body/N`,
`body/N..M`, a header, note, or comment name, `sections`, `comments`, or
`styles`; `SHEET` or `SHEET!A1:D20`; `slideN` or `slideN..M`.

`office edit FILE --ops OPS -o OUTPUT` applies a list of operations to a
.docx, .xlsx, or .pptx; `office create --kind docx|xlsx|pptx --ops OPS -o
OUTPUT` applies them to an empty document. `OPS` is a JSON list of objects
with an `op` name and its fields, `@FILE`, or `-` for standard input. Both
return `format`, `operations` (the count applied), and `warnings`. An unknown
operation or field, a missing field, or an address the document lacks fails
the command naming the operation and writes nothing. Parts no operation
changes are copied byte for byte. After Excel edits every formula that
depends on a changed cell is recalculated; a formula that cannot be evaluated
loses its stored value, the workbook is marked to recalculate when opened, and
`warnings` names the cells. The operations are listed in
`.agents/skills/pdf/references/office.md`. OpenDocument and RTF inputs are
refused by `office edit`.

Earlier releases ran `office run` (Python scripts inside LibreOffice),
`office export` through LibreOffice, and `convert from-office` through the
`office2pdf` converter. `office run` is gone; the other two are native.

### Rectangle coordinates

Every `rect` a result carries is `[x0, y0, x1, y1]` in points on the page's crop box, measured from its top-left corner with y increasing downward. `/Rotate` is ignored: a page rotated 90 or 270 degrees returns the same rectangle it returns unrotated, because extraction reads the unrotated page. To place a rectangle in PDF user space, the space of `/MediaBox`, `/CropBox` and an annotation `/Rect`, undo `/UserUnit` and flip once about the crop box top: `pdf_x = crop.x0 + x / unit` and `pdf_y = crop.y1 - y / unit`, where `unit` is `/UserUnit` (normally 1) and `crop` is the page's `/CropBox`, or its `/MediaBox` when the page sets no crop box. Two shortcuts are wrong: flipping about the displayed page height misses a cropped or origin-shifted page, and inverting MuPDF's page transformation matrix misses a page that combines an offset crop box with a nonzero `/Rotate`. Search rectangles are unions of cached word boxes rounded to 0.1 pt; `get text-blocks` reports the extractor's own block box unrounded, and the two agree within that rounding.

`edit add-text --at x,y` and `edit add-image --rect x0,y0,x1,y1` take positions in this frame, so a `search` rectangle can be used as given: `--at` is the start of the text's baseline, and `add-text --fit --rect x0,y0,x1,y1` draws the text at the largest size that fits the rectangle, no larger than `--size` when that is given. Both results carry `page` and `bbox`, the drawn box in the same frame. For text, `bbox` is the union of the new glyphs' extraction boxes rounded to 0.1 pt, which is what `search` returns for that text; for an image it is the box the image fills after keeping its aspect ratio and centring it in `--rect` (all of `--rect` with `--stretch`; the upright box around the turned image with `--rotate`). `--pages` draws on each listed page in the order given: `page` and `bbox` then describe the first, and `placements` lists `{page, bbox}` for every page drawn, one entry without `--pages`. `add-text` also reports `font`, the PostScript name of the face it drew with, and `size`, the font size it drew at, rounded to 0.01 pt.

`render --mark x0,y0,x1,y1`, repeatable, outlines a rectangle given in this frame on the rendered page, so a `search` rectangle or an `edit add-text` or `edit add-image` `bbox` can be checked as given, also on a rotated page; the result lists the marks in `marks`. `render --clip x0,y0,x1,y1` is measured on the page as displayed instead: `/Rotate` applied, from the top-left corner, y down, and cut to the page. The two frames agree only on a page without `/Rotate`; `inspect` reports `rotation`. For a crop box `W` points wide and `H` tall before rotation, this frame's `(x0, y0, x1, y1)` is the displayed `(H - y1, x0, H - y0, x1)` at 90 degrees, `(W - x1, H - y1, W - x0, H - y0)` at 180, and `(y0, W - x1, y1, W - x0)` at 270. A rectangle whose first coordinate is negative needs the `--clip=` or `--mark=` form, because a separate value that starts with `-` reads as an option.

`preflight` reports a page in its `empty_pages` finding when the page declares no font and no image. It does not extract page text, so a page that declares a font but draws no glyphs is not reported empty, and neither is a blank page whose font resources are inherited from the page tree.

`text` with `-o` and without `--layout` streams the page text to that file. The result then reports `page_count` and the file path in `outputs`, and carries no `pages` list. Without `-o` the result carries the per-page text in `pages`. `--layout` always returns the per-page layout in `pages`, with or without `-o`. `--pages RANGE` restricts every form to the listed pages, in the order given, and reads only those pages; each `pages` entry keeps its document page number. With `-o` the file holds the selected pages joined as before, `page_count` stays the document's page count, and `selected_pages` lists the page numbers written. A range outside the document fails before any text is written.

`get images` preserves stored compression where possible: `.jpg` for DCT, `.jp2` for JPX, `.tif` for CCITT, `.tiff` for CMYK rasters, and `.png` otherwise. A stencil mask is written with the PDF's sample values, not its painted appearance. Other supported streams are decoded and re-encoded by the native codecs; an unsupported encoding returns an error.

Every command that writes a file writes it the same way: through a new `.pdf-goat.PID.TOKEN.part` file beside the destination, recorded in the same journal, then given the destination's name only if nothing has it. An existing destination is refused, the command's own input among them, so no command writes over its input or another file. `convert audio`'s temporary file ends in the destination's extension (`.pdf-goat.PID.TOKEN.part.aiff`), because `say` picks the format from the name it writes. A command that writes several files into a directory (`split`, `render`, `get images`, `get attachments`, `compare visual`, `convert tables`) refuses a file there that has a name it writes. A failed run leaves neither file; one killed outright leaves the temporary file for the next command to remove.

`reorder --order` accepts a full permutation or a partial, ordered subset of a document's pages. Named pages come first, in the requested order; every page the caller does not name follows once, in its original relative order. A full permutation keeps its existing result: the output page order is exactly `--order`. `--order` may not name a page outside the range 1 to the document's page count, may not name the same page twice, and must name at least one page: an empty list is an error rather than a copy of the input. The empty list is an error in `reorder` alone. `delete --pages ""` writes a resaved file with every page kept, and `extract --pages ""` writes a page-less file that most readers refuse. A repeated page also means something different in those two verbs, and neither rejects it: `delete --pages 2,2` drops page 2 once, and `extract --pages 1,1` writes page 1 twice. A page list part whose number cannot be read, such as `x` or `-2`, fails with that part quoted; `2-` runs from page 2 to the last.

## Request envelope

Every live document request has this outer shape:

```json
{
  "protocol_version": 1,
  "request_id": "req_01K4D6EJ8S8E9WQ2J0R7C2Y6WA",
  "command": "change",
  "session_id": "session_01K4D6DZT0KR2N1F4J4BA8KX5P",
  "document_id": "doc_01K4D6E1X24TGXWQ2MY7H3BX5E",
  "if_revision": 12,
  "arguments": {}
}
```

`capabilities` omits session and document identity. `session open` omits those fields and supplies a source path plus the requested access grant in `arguments`; its response issues both IDs. Standalone verbs use their existing path arguments and the same structured result types.

`protocol_version` covers the envelope, errors, and receipts. Each family carries its own `schema_version`; a family schema bump does not change `protocol_version`.

Read-only commands may omit `if_revision` when the caller accepts the latest revision. A command that reuses a result set, selection, region, or object always supplies the revision that created it.

### Request identity and retries

For each `(session_id, request_id)`, the target protocol persists one canonical
request digest before it executes a side effect. Repeating the same ID and
digest returns the original response without another execution. Reusing the ID
with a different digest returns `invalid_request`.

After an unknown transport outcome, the caller uses `observe operation` with
the `request_id` to retrieve the attempt. It does not submit the side effect
again with a new ID.

## Open response

`session open` returns enough information to choose the next observation without reading every page:

- Document ID and revision.
- Source display name, working-copy state, `source_state`, and source and working-copy fingerprints. `source_state` is `matches_fingerprint`, `changed_externally`, or `source_missing`.
- Page count and page-size summary.
- Encryption and permissions.
- Digital-signature state.
- Outline depth and top-level entries.
- Counts for annotations, forms, attachments, and bookmarks when available without a full scan.
- Embedded-text coverage estimate.
- OCR and index state.
- Active warnings and degraded-mode state.

Unknown values are `null` with a reason. The system does not turn an expensive full scan into an implicit open step.

### Source-state transitions

Allowed transitions are:

```text
matches_fingerprint -> changed_externally
matches_fingerprint -> source_missing
changed_externally -> matches_fingerprint   only after explicit reload or source replacement
source_missing -> matches_fingerprint       only after explicit relocation or source replacement
```

No mutation or standalone read silently clears `changed_externally` or
`source_missing`.

## Observation

`observe` accepts a scope, fields, and response budget. Common scopes are:

- `document`
- `pages`
- `page`
- `objects`
- `selection`
- `result_set`
- `findings`
- `operation`

Budget fields include `max_pages`, `max_items`, `max_characters`, and `cursor`. Omitted budgets default to 8 pages, 200 items, and 20,000 characters. A truncated response always returns `next_cursor` and the exact omitted count when known.

Text blocks report:

- Page ID and current page index.
- Text.
- PDF-point bounds and page box.
- Reading-order position and confidence.
- Source: embedded text or OCR.
- Source revision.

The agent requests a render only when structure is insufficient. Typical reasons are handwriting, diagrams, overlapping objects, missing reading order, visual comparison, or redaction review.

## Search and reusable result sets

Search accepts `max_matches`, `max_characters`, and `cursor`. It returns a result-set ID and compact matches, with at most 200 matches and 20,000 characters by default. Each match has a result ID, page ID, text excerpt, bounds, source, and confidence where applicable. A truncated result returns `next_cursor` and the total match count when known.

A later command can target:

- Explicit page or object IDs.
- Result IDs from one result set.
- A named selection.
- A search predicate plus an expected match count.

The expected count is a mutation precondition. A redaction command that expected 18 account-number matches fails if the current revision has 17 or 19.

Result sets are revision-bound. A document change does not silently retarget them.

## Rendering

`render` writes PNG or JPEG output to the workspace and returns:

- File path.
- Media type.
- Pixel dimensions.
- SHA-256 digest.
- Page ID, page box, rotation, PDF-point region, and render scale.
- Overlay legend when object IDs are drawn.

The protocol never returns base64 image bytes by default. A caller can render one page, a page range, or one rectangle. Full-document rendering requires an explicit page range and becomes a job.

## Changes and transactions

A `change` request contains one or more operations that commit atomically. Operations use typed names such as:

- `pages.rotate`
- `pages.reorder`
- `annotate.highlight`
- `form.set_value`
- `security.apply_redactions`
- `edit.replace_text`
- `document.undo`
- `document.redo`
- `document.export_copy`

Example:

```json
{
  "protocol_version": 1,
  "request_id": "req_01K4D71DVX9CQQQEV6GM2R4XQG",
  "command": "change",
  "session_id": "session_01K4D6DZT0KR2N1F4J4BA8KX5P",
  "document_id": "doc_01K4D6E1X24TGXWQ2MY7H3BX5E",
  "if_revision": 12,
  "arguments": {
    "dry_run": false,
    "operations": [
      {
        "name": "pages.rotate",
        "page_ids": ["page_01K4D6F9H12Z3M8VSKRY1V4Q8T"],
        "degrees": 90
      }
    ]
  }
}
```

The engine validates all operations before applying the first one.

### Mutation attempt states

Allowed transitions are:

```text
received -> rejected
received -> executing -> failed
received -> executing -> applied
```

`rejected`, `failed`, and `applied` are terminal. `rejected` means validation,
permission, dry-run, or revision checks failed before execution. `failed`
means execution or independent verification failed. Both leave the live
revision unchanged and create no final output path. A safe temporary artifact
may remain in diagnostic data.

The engine applies operations and runs independent checks against candidate
bytes. It commits the working copy, revision, effect, and receipt before it
returns `applied`.

Undo and redo are transactions. They take the top `undo_id` or `redo_id` from the current session stack, increment the revision, and return an inverse receipt. An older or expired ID fails with `precondition_failed`; undo IDs are not durable history capabilities.

`document.export_copy` writes a new file, leaves the working-copy revision unchanged, and returns a receipt with an `outputs` entry. It requires the `export_copy` grant.

A dry run is mandatory for:

- Permanent redaction.
- Sanitization.
- Flattening.
- Certificate signing.
- Editing a signed document.
- Replacing the full document with transformer output.
- Any operation that reports an uncertain target or lossy conversion.

A dry run returns exact targets, signature effects, permissions, expected output, validation steps, warnings, and a `dry_run_digest` over the current revision, canonical operations, and resolved target IDs. Applying a mandatory-dry-run operation must repeat the same operations at the same revision and supply that digest. No mutable plan object is stored.

## Receipts

Every attempted state-changing operation returns and persists a receipt. This
is an abbreviated successful receipt:

```json
{
  "operation_id": "op_01K4D72T59JHF6FPEK3TD76V1E",
  "status": "applied",
  "document_id": "doc_01K4D6E1X24TGXWQ2MY7H3BX5E",
  "revision_before": 12,
  "revision_after": 13,
  "changed": [
    {
      "page_id": "page_01K4D6F9H12Z3M8VSKRY1V4Q8T",
      "kind": "page_rotation",
      "before": 0,
      "after": 90
    }
  ],
  "outputs": [],
  "identity_map": null,
  "undo_id": "undo_01K4D72T5J5Y4DFFDVBF5H0VZR",
  "redo_id": null,
  "verification": {
    "status": "passed",
    "checks": ["page_rotation", "document_reopen"]
  },
  "warnings": []
}
```

A complete receipt also includes:

- `request_id`: the request used for idempotency.
- `request_digest`: the digest of the canonical request body.
- `protocol_version` and the family `schema_version`.
- `status`: `rejected`, `failed`, or `applied`.
- `operations`: canonical operation names without secret argument values.
- `error`: `null` for `applied`; otherwise `{code, message, recovery}`.
- `verification.results`: one object per check with `name`, `read_path`,
  `status`, the checked revision or output digest, and `artifact_path` when
  applicable.

For `rejected` and `failed`, `revision_after == revision_before`, `changed == []`,
and `outputs == []` for final outputs. Both statuses set `undo_id == null` and
`redo_id == null`.

An export or split keeps one `outputs` entry per file with path, media type,
SHA-256 digest, and page IDs when applicable. If a requested final path exists,
the operation returns `precondition_failed` with the current digest and does
not overwrite it. A whole-document replacement adds an `identity_map` with
unambiguous before and after page and object IDs plus unresolved entries.
Unresolved entries mark their findings and selections stale.

A process exit code is not verification. The workflow handler defines observable postconditions, and the engine checks them before returning `applied`.

## Verification

`verify` takes an `operation_id` and reruns that operation's required checks against persisted document bytes or output artifacts. It returns the operation ID, checked revision or output digest, overall status, and one result per check with the check name, independent read path, status, and artifact path when applicable.

Capability schemas own the required check list. Read paths include extraction, object inspection, raster comparison, OCR, signature validation, and document reopen. Redaction requires extraction, object inspection, raster comparison, re-OCR of every redacted page, and document reopen. The receipt records checks performed at commit time; `verify` is a repeatable later observation, not a copy of that receipt.

## Long-running jobs

`job start` validates and queues OCR, full comparison, conversion, optimization, repair, indexing, and large exports, then returns a job ID. The request names the operation, input revision, and family schema version.

A job record reports:

- State: `queued`, `running`, `cancelling`, `paused`, `completed`, `failed`, or `cancelled`.
- Current unit and total units when known.
- Last completed page or object.
- Current phase.
- Whether cancellation is available at the current boundary.
- Input revision and source fingerprint.
- Capability and schema version.
- Last durable checkpoint and its version.
- Temporary output path when produced.
- Candidate-output validation and the later `import_operation_id` when imported.

Cancellation is cooperative at page, tile, or transformer-process boundaries. A resumable cancellation ends in `paused`; work without a safe checkpoint ends in `cancelled`. The protocol does not claim immediate cancellation inside an Apple framework call that has no cancellation API.

Allowed job transitions are:

```text
queued -> running | cancelled | failed
running -> cancelling | completed | failed
cancelling -> paused | cancelled | failed
paused -> queued
```

`completed`, `failed`, and `cancelled` are terminal. A successful `job resume`
moves `paused` to `queued`. For resumable work, `job cancel` moves
`running -> cancelling -> paused`. For work without a safe checkpoint, it moves
`running -> cancelling -> cancelled`.

`completed` means that the job produced and validated a candidate output. It
does not mean that the live document changed. Import remains a separate
`change` with the job input revision. The job record stores the later
`import_operation_id`; it does not claim a final operation receipt before
import.

`job resume` names a paused job ID. It returns `stale_revision` when the working
copy changed, `source_changed` when the source fingerprint changed, or
`precondition_failed` when the capability schema or checkpoint format no longer
matches. A failed resume leaves the job `paused` and preserves its checkpoint
and temporary output. Importing completed job output is a `change` whose
`if_revision` equals the job input revision. A mismatch preserves the temporary
output and leaves the live document unchanged.

## Errors

Errors have stable machine codes and human-readable recovery data.

| Code | Meaning | Recovery data |
| --- | --- | --- |
| `invalid_request` | The request mixes profiles or omits required identity | Accepted standalone or live request shape |
| `session_unavailable` | The selected app session or local IPC route is unavailable | App and consent state plus safe retry action |
| `source_changed` | Source bytes differ or the source is active in another owner | Before and after fingerprints, live session when present, and reload or keep-working-copy choices |
| `precondition_failed` | A declared count, stack position, permission, or other mutation condition differs | Expected value, actual value, and the smallest resolving observation |
| `dry_run_required` | A required digest is absent or does not match this revision and operation | Required dry-run arguments and mismatch reason |
| `stale_revision` | The working copy changed | Current revision and changed object summary |
| `stale_reference` | A result, region, or object no longer names current content | Current revision and replacement observation hint |
| `needs_password` | The document is locked | Encryption type and allowed next action |
| `permission_denied` | PDF or system permission blocks the operation | Permission and affected operation |
| `signature_would_break` | The operation changes signed bytes | Signature identities and save-copy option |
| `unsupported_content` | The selected engine cannot perform the operation correctly | Missing capability and available non-mutating observations |
| `validation_failed` | Proposed output failed a workflow postcondition | Failed checks and preserved temporary output when safe |
| `worker_failed` | The out-of-process worker failed | Exit status, bounded diagnostic path, and unchanged revision |
| `cancelled` | The caller cancelled at a supported boundary | Last completed unit and unchanged revision |
| `degraded_document` | The file crossed a measured performance or parser boundary | Active degraded mode and available operations |

`invalid_request` also covers reuse of one `request_id` with a different
request digest. `precondition_failed` also covers an existing output path and
a job schema or checkpoint mismatch.

For an unsupported operation, the app returns `unsupported_content` and does
not change the document.

## Access and safety

Agent access has three session grants:

- `inspect`
- `edit_working_copy`
- `export_copy`

The user grants a level for the session. Reversible edits do not prompt again. Permanent overwrite of the source remains a human Save or Replace action in the native app.

The `inspect` grant permits an explicit `remember` action because it changes workspace records, not PDF bytes. `edit_working_copy` and `export_copy` control their named effects.

A transformer job receives no account credential, private key, or unrelated
file access. An encrypt or decrypt job may receive one operation-scoped PDF
password through an inherited anonymous pipe or private file descriptor. A
password never enters command arguments, environment variables, receipts,
logs, saved commands, durable state, or MCP responses. The native worker
interface removes the current password-on-argv options.

## Saved workspace records

`remember` saves only one of these records:

- Bookmark.
- Named selection.
- Finding.

A named selection has a durable selection identity. A finding has a finding ID
and requires document ID, source revision, page or object evidence, quoted text
or region, author, and confidence. `remember` returns the record ID, source
revision, and a receipt.

A finding has one allowed state transition:

```text
current -> stale
```

A revision that touches cited evidence makes the finding stale. Revalidation
creates a new finding ID and evidence link. The old finding remains stale and
unchanged.

Search indexes, OCR output, thumbnails, and temporary result sets are caches. They are not findings.

Worker-produced text first returns as a file-backed artifact with a digest and source provenance. It becomes an observation or evidence source only after `DocumentEngine` imports and validates it against the named revision.

`remember` accepts only the three record types above. The
[feature ledger](FEATURES.md#product-exclusions) owns excluded product scope.

## MCP mapping

`pdf-goat-mcp` serves the standalone commands to MCP clients over stdio. It adds no PDF logic, policy, state, or retries: every call runs the `pdf-goat` binary in the directory of the server's own resolved executable as `pdf-goat --agent ...`, one child process per call, with no shell and an empty stdin. When that binary is missing, the server exits with status 1 and names the path it expected. `cargo build --release -p pdf-goat` builds both binaries, and the `pdf-goat-mcp` launcher in the repository root runs the release build.

| Tool | Arguments | Runs | Annotations |
| --- | --- | --- | --- |
| `capabilities` | `selector?` | `capabilities [selector]` | read-only, idempotent, closed world |
| `run` | `command`, `args?` | the words of `command`, then `args`, one token per item | destructive, not idempotent, open world |
| `render` | `file`, `page?` (1), `dpi?` (96), `clip?`, `marks?` | `render FILE --pages PAGE --dpi DPI [--clip=CLIP] [--mark=MARK]... -o SESSION/render-N` | read-only, idempotent, closed world |

`run` is destructive because the commands it runs write and replace files, and open world because results carry timestamps and `setup` downloads. `clip` and each of `marks` are `"x0,y0,x1,y1"` strings or `[x0, y0, x1, y1]` arrays, so a `search` `rect` or an edit's `bbox` passes as given, in the frames given under [Rectangle coordinates](#rectangle-coordinates).

The resource `pdf-goat://capabilities` and the template `pdf-goat://capabilities/{selector}` return the same JSON as the `capabilities` tool, typed `application/json`. A selector `pdf-goat` rejects returns a resource-not-found error carrying its message.

A tool result holds, in order:

- The command's JSON, compact, with the keys in `pdf-goat`'s order. Output that is not JSON, such as `--help`, comes back as text.
- For a successful command, the PNG and JPEG files in `outputs` as images: the first four of at most 5 MiB each.
- A note when the JSON was shortened, an image was left out, stderr was longer than comes back, or a failed command printed no JSON.
- The last 4,000 characters of stderr, when it is not empty. A longer stderr is saved byte for byte as `stderr-N.txt` in the session directory, and the note names that file.

Compact JSON over 24,000 bytes comes back shortened: the same top-level keys in the same order, with each value over 1,000 bytes replaced by a marker such as `"[omitted: array of 312 items, 1180342 bytes]"` (`array of N items`, `object of N keys`, or `string of N characters`). The command's stdout is saved byte for byte as `result-N.json` in the session directory, and the note names that file.

A command that exits nonzero or reports `"ok": false` returns a tool error (`isError: true`) with its JSON and stderr. An argument of the wrong type, a missing required argument, or an unknown argument name also returns a tool error, and nothing runs; a `page` or `dpi` below 1 reaches `pdf-goat`, which rejects it. An unknown tool name is a protocol error.

Each server process keeps one session directory under the system temporary directory for renders and saved results, and removes it when it exits on a closed stdin, SIGTERM, or SIGINT. A cancelled request sends its child SIGTERM, then SIGKILL after three seconds, and reaps it. When stdin closes, running calls get the transport's five-second drain to finish before they are cancelled; SIGTERM or SIGINT cancels them at once. The server exits only after every child has been reaped. There are no other timeouts.

The server instructions ask an agent to find commands with `capabilities`, read every written file back through another command, and look at the changed region with `render` before it reports a change.

The live-protocol mapping remains a later milestone: one tool per live family, with resources for open document summaries, paged observations, job and receipt records, and rendered artifact metadata.

An agent can call `pdf-goat` directly without loading MCP schemas.

## Protocol acceptance tests

The protocol is ready when an agent can complete these without UI automation:

1. **Milestone 2:** Open a document, inspect its outline, find a phrase, render one ambiguous region, and cite the correct page and bounds.
2. **Milestone 2:** Reorder and rotate pages in one transaction, verify the result, undo it, and prove the original order returned.
3. **Milestone 5:** Mark and apply redactions to a copy, then prove the target text is absent from extraction, objects, re-OCR, and pixels.
4. **Milestone 4:** Start OCR on a scanned document, observe progress, cancel it at a resumable boundary, resume from the checkpoint, and keep the UI responsive.
5. **Milestone 2:** Detect an external edit and reject a stale mutation without changing either file.
6. **Milestone 4:** Save a finding with evidence, change the cited page, and observe that the finding becomes stale.

## Deterministic synthetic acceptance matrix

Use a fixed synthetic fixture `doc-A` at revision 12 with stable page IDs
`page-A` and `page-B`. Use fixed request IDs and output paths. These names are
test fixtures, not production examples.

| Case | Initial state and action | Required result |
| --- | --- | --- |
| Exact duplicate | Send `pages.rotate` twice with the same `request_id`, digest, and `if_revision: 12` | One revision increment, one effect, and the same receipt returned twice |
| Conflicting duplicate | Reuse the same `request_id` with different degrees | `invalid_request`; revision remains 13 |
| Lost response | Apply once, drop the response, then query by `request_id` | Original `applied` receipt returns; no mutation is replayed |
| Stale revision | Send a change with `if_revision: 11` | `stale_revision`; failure receipt has revision 12 before and after |
| Atomic batch | Send two operations where the second has an invalid target | Neither operation applies; no undo ID or final output |
| Verification failure | Inject a failed reopen check after candidate generation | Live revision remains 12; no final path; safe temporary artifact is reported |
| Dry-run mismatch | Dry-run at revision 12, advance to 13, then apply the old digest | `dry_run_required` or `stale_revision`; no effect |
| Duplicate undo | Send the same undo request twice with one `request_id` | One undo transaction and one revision increment |
| Output collision | Seed the export path with known bytes, then export to it | `precondition_failed`; seeded bytes and digest remain unchanged |
| External source edit | Change the source fingerprint before a standalone command | `source_changed`; no output file |
| Resumable cancellation | Cancel OCR after checkpoint page 8 | `running -> cancelling -> paused`; checkpoint remains page 8 |
| Stale resume | Edit the live document, then resume that paused OCR job | `stale_revision`; job stays paused and checkpoint remains page 8 |
| Nonresumable cancellation | Cancel inside work with no safe checkpoint | `running -> cancelling -> cancelled`; live revision unchanged |
| Late job output | Complete a worker job from revision 12 after the document reaches 13, then import | Import returns `stale_revision`; candidate output remains available |
| Crash recovery | Crash after effect durability but before response delivery, then relaunch | Lookup returns the persisted receipt; the revision number is not reused |
| Ambiguous replacement | Replace the whole document with two ambiguous page matches | `identity_map` has unresolved entries; affected selections and findings become stale |
| Duplicate remember | Submit one `remember` request twice with the same request ID | One record ID and one receipt |
| Finding staleness | Change the cited region of a current finding | Finding changes to stale and keeps old evidence |
| Finding revalidation | Revalidate a stale finding at a newer revision | New finding ID; old finding remains stale |
| Grant denial | Run `change` with only `inspect` | `permission_denied`; no revision or workspace mutation |
| Bounded observation | Observe 9 pages with defaults | 8 pages, `next_cursor`, and exact omitted count when known |
| Unknown open field | Make attachment count require a full scan | `null` plus a reason; open does not perform the scan |
