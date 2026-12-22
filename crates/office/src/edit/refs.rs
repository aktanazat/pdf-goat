//! The one place that knows everywhere a workbook names cells: cell formulas (shared,
//! array, and data-table ranges too), defined names (print areas and filters among
//! them), merges, links, selections and panes, conditional formats and data validations
//! with their formulas (Excel 2010's extension lists too), sparklines, auto filters and
//! sorts, comments and the drawings of their notes, threaded comments, tables, pivot
//! tables and their caches' sources, drawing anchors, chart series, page breaks,
//! protected ranges, and the sheet positions names and views count by.
//! Inserting and deleting rows or columns, renaming, deleting, and adding sheets all go
//! through here; whatever it cannot move is named in a warning.

use std::collections::BTreeMap;

use goat_common::GoatError;

use crate::formula::{Token, render, shift, tokenize};
use crate::sheet::cells::{Range, column_name, parse_range, parse_ref};
use crate::xml::{NodeId, Ns, Xml};

use super::Edits;
use super::sheet::{Entry, attr_u32, entries};

/// A change to where a workbook's cells are.
pub enum Move<'a> {
    /// `count` rows (or columns) inserted (`delta` > 0) or deleted (`delta` < 0) at
    /// `at`, from 0, on `sheet`.
    Shift {
        sheet: &'a str,
        rows: bool,
        at: u32,
        delta: i64,
    },
    /// A sheet renamed.
    Rename { from: &'a str, to: &'a str },
    /// A sheet deleted: what it named becomes `#REF!`.
    Remove { sheet: &'a str },
}

/// One planned change to a part's tree, so that parts an operation leaves alone are not
/// written anew.
pub enum Change {
    Attr(NodeId, &'static str, String),
    RemoveAttr(NodeId, &'static str),
    Text(NodeId, String),
    Detach(NodeId),
}

/// Applies `changes` to `part`, writing it only when there are any.
pub fn commit(edits: &mut Edits<'_>, part: &str, changes: Vec<Change>) -> Result<(), GoatError> {
    if changes.is_empty() {
        return Ok(());
    }
    let xml = edits.write(part)?;
    for change in changes {
        match change {
            Change::Attr(node, name, value) => xml.set_attr(node, name, &value),
            Change::RemoveAttr(node, name) => xml.remove_attr(node, name),
            Change::Text(node, text) => xml.set_text(node, &text),
            Change::Detach(node) => xml.detach(node),
        }
    }
    Ok(())
}

/// What the walk could not carry over, for the warning.
#[derive(Default)]
struct Notes {
    /// Formulas whose references were deleted, now `#REF!`.
    lost: Vec<String>,
    /// Things left as they were, each named.
    unmoved: Vec<String>,
}

/// Moves one coordinate by an insertion (`delta` > 0) or deletion (`delta` < 0) at `at`;
/// `None` when a deletion removes it.
pub fn moved(index: u32, at: u32, delta: i64) -> Option<u32> {
    if index < at {
        return Some(index);
    }
    if delta < 0 && i64::from(index) < i64::from(at) - delta {
        return None;
    }
    u32::try_from(i64::from(index) + delta).ok()
}

/// A range after an insertion or deletion: its ends move, and a deletion inside it
/// shrinks it; `None` when it is deleted whole.
pub fn moved_range(range: Range, rows: bool, at: u32, delta: i64) -> Option<Range> {
    let (a, b) = if rows {
        (range.r1, range.r2)
    } else {
        (range.c1, range.c2)
    };
    let (a, b) = if delta < 0 {
        let end = i64::from(at) - delta;
        let first = moved(a, at, delta).or_else(|| u32::try_from(i64::from(at)).ok());
        let last = if i64::from(b) < end && b >= at {
            u32::try_from(i64::from(at) - 1).ok()
        } else {
            moved(b, at, delta)
        };
        match (first, last) {
            (Some(first), Some(last)) if first <= last && !(a >= at && i64::from(b) < end) => {
                (first, last)
            }
            _ => return None,
        }
    } else {
        (moved(a, at, delta)?, moved(b, at, delta)?)
    };
    let limit = if rows { 1_048_575 } else { 16_383 };
    // Whole rows and columns stay whole; other ranges pushed off the sheet are cut.
    let whole = if rows {
        range.r2 >= limit
    } else {
        range.c2 >= limit
    };
    if a > limit {
        return None;
    }
    let b = if whole { limit } else { b.min(limit) };
    Some(if rows {
        Range {
            r1: a,
            r2: b,
            ..range
        }
    } else {
        Range {
            c1: a,
            c2: b,
            ..range
        }
    })
}

/// `A1` or `A1:C4`.
pub fn range_text(range: &Range) -> String {
    let a = format!("{}{}", column_name(range.c1), range.r1 + 1);
    if range.c1 == range.c2 && range.r1 == range.r2 {
        a
    } else {
        format!("{a}:{}{}", column_name(range.c2), range.r2 + 1)
    }
}

/// A reference without its sheet after an insertion or deletion, keeping `$` marks.
fn move_reference(text: &str, rows: bool, at: u32, delta: i64) -> Option<String> {
    let parts: Vec<&str> = text.split(':').collect();
    let range = parse_range(text)?;
    let new = moved_range(range, rows, at, delta)?;
    let whole_columns = range.r1 == 0 && range.r2 >= 1_048_575;
    let whole_rows = range.c1 == 0 && range.c2 >= 16_383;
    let write = |part: &str, col: u32, row: u32| {
        let absolute_col = part.starts_with('$');
        let absolute_row = part.trim_start_matches('$').contains('$');
        let mut out = String::new();
        if !whole_rows {
            if absolute_col {
                out.push('$');
            }
            out.push_str(&column_name(col));
        }
        if !whole_columns {
            if absolute_row {
                out.push('$');
            }
            out.push_str(&(row + 1).to_string());
        }
        out
    };
    let first = write(parts[0], new.c1, new.r1);
    if parts.len() == 1 {
        return Some(first);
    }
    Some(format!("{first}:{}", write(parts[1], new.c2, new.r2)))
}

/// The sheet names a reference's prefix holds: one, or two for a 3-D reference.
fn sheet_names(prefix: &str) -> Vec<String> {
    let unquoted = match prefix.strip_prefix('\'').and_then(|p| p.strip_suffix('\'')) {
        Some(inner) => inner.replace("''", "'"),
        None => prefix.to_owned(),
    };
    unquoted.split(':').map(str::to_owned).collect()
}

/// A prefix for sheet names, quoted when a name needs it.
fn quote_sheets(names: &[String]) -> String {
    let plain = names.iter().all(|name| {
        name.chars().all(|c| c.is_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && parse_ref(&format!("{name}1")).is_none()
    });
    let joined = names.join(":");
    if plain {
        joined
    } else {
        format!("'{}'", joined.replace('\'', "''"))
    }
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// A formula's text after `change`, read on sheet `context` (`None` where every
/// reference names its sheet, as in charts); `None` when nothing in it moves. `place`
/// names the formula in warnings.
fn formula(
    change: &Move<'_>,
    text: &str,
    context: Option<&str>,
    place: &dyn Fn() -> String,
    notes: &mut Notes,
) -> Option<String> {
    let mut tokens = tokenize(text);
    let mut changed = false;
    let mut lost = false;
    for token in &mut tokens {
        let is_name = matches!(token, Token::Name(_));
        let (Token::Reference(reference) | Token::Name(reference)) = token else {
            continue;
        };
        let reference = reference.clone();
        let (prefix, rest) = match reference.rsplit_once('!') {
            Some((prefix, rest)) => (Some(prefix.to_owned()), rest.to_owned()),
            None => (None, reference.clone()),
        };
        // Another workbook's cells are not this workbook's to move.
        if prefix
            .as_deref()
            .is_some_and(|p| p.starts_with('[') || p.starts_with("'["))
            || rest.contains('[')
        {
            continue;
        }
        let names = prefix.as_deref().map(sheet_names);
        let new = match change {
            Move::Shift {
                sheet,
                rows,
                at,
                delta,
            } => {
                if is_name {
                    continue;
                }
                let target = match &names {
                    Some(names) if names.len() == 1 => same(&names[0], sheet),
                    Some(names) => {
                        if names.iter().any(|n| same(n, sheet)) {
                            notes
                                .unmoved
                                .push(format!("the 3-D reference {reference} in {}", place()));
                        }
                        false
                    }
                    None => context.is_some_and(|c| same(c, sheet)),
                };
                if !target {
                    continue;
                }
                match (move_reference(&rest, *rows, *at, *delta), &prefix) {
                    (Some(new), Some(prefix)) => Token::Reference(format!("{prefix}!{new}")),
                    (Some(new), None) => Token::Reference(new),
                    (None, _) => {
                        lost = true;
                        Token::Error("#REF!".into())
                    }
                }
            }
            Move::Rename { from, to } => {
                let Some(names) = names.filter(|n| n.iter().any(|n| same(n, from))) else {
                    continue;
                };
                let renamed: Vec<String> = names
                    .iter()
                    .map(|n| {
                        if same(n, from) {
                            (*to).to_owned()
                        } else {
                            n.clone()
                        }
                    })
                    .collect();
                let text = format!("{}!{rest}", quote_sheets(&renamed));
                if is_name {
                    Token::Name(text)
                } else {
                    Token::Reference(text)
                }
            }
            Move::Remove { sheet } => {
                if !names.is_some_and(|n| n.iter().any(|n| same(n, sheet))) {
                    continue;
                }
                lost = true;
                Token::Error("#REF!".into())
            }
        };
        if new != *token {
            *token = new;
            changed = true;
        }
    }
    if lost {
        notes.lost.push(place());
    }
    changed.then(|| render(&tokens))
}

/// A space-separated list of ranges on the moved sheet after a shift: `Some` with the
/// new list (empty when every range is deleted), `None` when nothing changes.
fn range_list(text: &str, rows: bool, at: u32, delta: i64) -> Option<String> {
    let new: Vec<String> = text
        .split_whitespace()
        .filter_map(|part| parse_range(part).and_then(|r| moved_range(r, rows, at, delta)))
        .map(|r| range_text(&r))
        .collect();
    let new = new.join(" ");
    (new != text.split_whitespace().collect::<Vec<_>>().join(" ")).then_some(new)
}

/// Whether a shift cuts through `range` without taking all of it: rows inserted
/// strictly inside it, or deleted over part of it.
fn cuts(range: &Range, rows: bool, at: u32, delta: i64) -> bool {
    let (a, b) = if rows {
        (range.r1, range.r2)
    } else {
        (range.c1, range.c2)
    };
    if delta > 0 {
        return at > a && at <= b;
    }
    let end = i64::from(at) - delta;
    let overlaps = i64::from(a) < end && b >= at;
    let whole = a >= at && i64::from(b) < end;
    overlaps && !whole
}

/// The parts that hang off a sheet and name its cells.
struct Related {
    comments: Vec<String>,
    notes: Vec<String>,
    threaded: Vec<String>,
    tables: Vec<(String, String)>,
    drawings: Vec<String>,
    pivots: Vec<String>,
}

fn related(edits: &mut Edits<'_>, part: &str) -> Result<Related, GoatError> {
    let rels = edits.rels(part)?;
    let internal = |kind: &str| -> Vec<String> {
        rels.all_of(kind)
            .filter(|r| !r.external)
            .map(|r| r.target.clone())
            .collect()
    };
    Ok(Related {
        comments: internal("comments"),
        notes: internal("vmlDrawing"),
        threaded: internal("threadedComment"),
        tables: rels
            .all_of("table")
            .filter(|r| !r.external)
            .map(|r| (r.id.clone(), r.target.clone()))
            .collect(),
        drawings: internal("drawing"),
        pivots: internal("pivotTable"),
    })
}

/// Every chart part in the workbook, from the drawings of its sheets and chart sheets.
pub fn charts(edits: &mut Edits<'_>, main: &str) -> Result<Vec<String>, GoatError> {
    let mut holders: Vec<String> = entries(edits, main)?.into_iter().map(|e| e.part).collect();
    holders.extend(
        edits
            .rels(main)?
            .all_of("chartsheet")
            .filter(|r| !r.external)
            .map(|r| r.target.clone()),
    );
    let mut out = Vec::new();
    for holder in holders {
        let drawings: Vec<String> = edits
            .rels(&holder)?
            .all_of("drawing")
            .filter(|r| !r.external)
            .map(|r| r.target.clone())
            .collect();
        for drawing in drawings {
            let rels = edits.rels(&drawing)?;
            for rel in rels.list.iter().filter(|r| !r.external) {
                if (crate::package::rel_kind_is(&rel.kind, "chart")
                    || crate::package::rel_kind_is(&rel.kind, "chartEx"))
                    && edits.exists(&rel.target)
                    && !out.contains(&rel.target)
                {
                    out.push(rel.target.clone());
                }
            }
        }
    }
    Ok(out)
}

/// Rewrites every formula in `part`: cell formulas, conditional format and validation
/// formulas, table column formulas, and extension-list formulas (`xm:f`). `label` names
/// the part in warnings: a sheet's name, which a cell's reference follows.
fn part_formulas(
    edits: &mut Edits<'_>,
    part: &str,
    label: &str,
    change: &Move<'_>,
    context: Option<&str>,
    notes: &mut Notes,
) -> Result<(), GoatError> {
    let xml = edits.read(part)?;
    let mut changes = Vec::new();
    for node in xml.descendants(xml.root()) {
        if !matches!(
            xml.local(node),
            "f" | "formula"
                | "formula1"
                | "formula2"
                | "calculatedColumnFormula"
                | "totalsRowFormula"
        ) {
            continue;
        }
        let text = xml.text(node);
        if text.is_empty() {
            continue;
        }
        let place = || match xml
            .parent(node)
            .filter(|&p| xml.local(p) == "c")
            .and_then(|p| xml.attr(p, Ns::None, "r"))
        {
            Some(cell) => format!("{label}!{cell}"),
            None => label.to_owned(),
        };
        if let Some(new) = formula(change, &text, context, &place, notes) {
            changes.push(Change::Text(node, new));
        }
    }
    commit(edits, part, changes)
}

/// The shared-formula groups of a sheet part: by index, the master cell's position and
/// formula, and the follower cells' formula elements with their positions.
type Groups = BTreeMap<String, (Option<(u32, u32, NodeId, String)>, Vec<(u32, u32, NodeId)>)>;

fn shared_groups(xml: &Xml) -> Groups {
    let mut groups: Groups = BTreeMap::new();
    for f in xml.descendants(xml.root()) {
        if xml.local(f) != "f"
            || xml.attr(f, Ns::None, "t").as_deref() != Some("shared")
            || !xml.parent(f).is_some_and(|c| xml.local(c) == "c")
        {
            continue;
        }
        let (Some(si), Some((col, row))) = (
            xml.attr(f, Ns::None, "si").map(|s| s.into_owned()),
            xml.parent(f)
                .and_then(|c| xml.attr(c, Ns::None, "r"))
                .and_then(|r| parse_ref(&r)),
        ) else {
            continue;
        };
        let text = xml.text(f).into_owned();
        let group = groups.entry(si).or_default();
        if text.is_empty() {
            group.1.push((col, row, f));
        } else if group.0.is_none() {
            group.0 = Some((col, row, f, text));
        }
    }
    groups
}

/// Chooses a shared formula's group by its cells and its first cell's formula.
pub type Pick<'a> = dyn Fn(&[(u32, u32)], &str) -> bool + 'a;

/// Writes each shared formula of `part` whose group `pick` chooses (given the group's
/// cells and master formula) out in full in every cell of the group, so that its cells
/// can change or move one by one.
pub fn unshare(edits: &mut Edits<'_>, part: &str, pick: &Pick<'_>) -> Result<(), GoatError> {
    let xml = edits.read(part)?;
    let mut changes = Vec::new();
    for (master, followers) in shared_groups(xml).into_values() {
        let Some((mc, mr, master_node, text)) = master else {
            continue;
        };
        let mut cells = vec![(mc, mr)];
        cells.extend(followers.iter().map(|&(c, r, _)| (c, r)));
        if !pick(&cells, &text) {
            continue;
        }
        for node in std::iter::once(master_node).chain(followers.iter().map(|f| f.2)) {
            changes.push(Change::RemoveAttr(node, "t"));
            changes.push(Change::RemoveAttr(node, "si"));
            changes.push(Change::RemoveAttr(node, "ref"));
        }
        for &(col, row, node) in &followers {
            let dc = i64::from(col) - i64::from(mc);
            let dr = i64::from(row) - i64::from(mr);
            changes.push(Change::Text(node, shift(&text, dc, dr)));
        }
    }
    commit(edits, part, changes)
}

/// The ranges array formulas and data tables of a sheet part cover, with their first
/// cells.
pub fn arrays(xml: &Xml) -> Vec<Range> {
    xml.descendants(xml.root())
        .filter(|&f| {
            xml.local(f) == "f"
                && matches!(
                    xml.attr(f, Ns::None, "t").as_deref(),
                    Some("array" | "dataTable")
                )
        })
        .filter_map(|f| xml.attr(f, Ns::None, "ref").and_then(|r| parse_range(&r)))
        .collect()
}

/// Whether `formula`, read on `context`, names a cell of `sheet`.
fn reads_sheet(text: &str, context: &str, sheet: &str) -> bool {
    tokenize(text).iter().any(|token| match token {
        Token::Reference(reference) => match reference.rsplit_once('!') {
            Some((prefix, _)) => sheet_names(prefix).iter().any(|n| same(n, sheet)),
            None => same(context, sheet),
        },
        _ => false,
    })
}

/// Applies `change` to everything in the workbook that names cells.
pub fn apply(edits: &mut Edits<'_>, main: &str, change: &Move<'_>) -> Result<(), GoatError> {
    let list = entries(edits, main)?;
    let mut notes = Notes::default();
    if let Move::Shift {
        sheet,
        rows,
        at,
        delta,
    } = change
    {
        let Some(entry) = list.iter().find(|e| same(&e.name, sheet)) else {
            return crate::package::fail(format!("the workbook has no sheet {sheet:?}"));
        };
        // Excel cannot change part of an array formula or data table.
        let xml = edits.read(&entry.part)?;
        if let Some(cut) = arrays(xml)
            .into_iter()
            .find(|r| cuts(r, *rows, *at, *delta))
        {
            return crate::package::fail(format!(
                "the change cuts through the array formula in {}!{}; Excel cannot change part of an array",
                entry.name,
                range_text(&cut)
            ));
        }
        // Shared formulas copy their first cell's formula by offset, which no longer
        // holds once rows move between them or what they read moves.
        for other in &list {
            let on_sheet = same(&other.name, sheet);
            let context = other.name.clone();
            unshare(edits, &other.part, &|_, text| {
                on_sheet || reads_sheet(text, &context, sheet)
            })?;
        }
        shift_sheet(edits, entry, *rows, *at, *delta, &mut notes)?;
    }
    for entry in &list {
        if matches!(change, Move::Remove { sheet } if same(&entry.name, sheet)) {
            continue;
        }
        let label = quote_sheets(std::slice::from_ref(&entry.name));
        part_formulas(
            edits,
            &entry.part,
            &label,
            change,
            Some(&entry.name),
            &mut notes,
        )?;
        let related = related(edits, &entry.part)?;
        for (_, table) in &related.tables {
            if edits.exists(table) {
                let label = format!("the table {table}");
                part_formulas(edits, table, &label, change, Some(&entry.name), &mut notes)?;
            }
        }
    }
    for chart in charts(edits, main)? {
        let label = format!("the chart {chart}");
        part_formulas(edits, &chart, &label, change, None, &mut notes)?;
    }
    pivot_sources(edits, main, change, &mut notes)?;
    defined_names(edits, main, &list, change, &mut notes)?;
    if !notes.lost.is_empty() {
        notes.lost.sort();
        notes.lost.dedup();
        let shown: Vec<&str> = notes.lost.iter().take(10).map(String::as_str).collect();
        edits.warnings.note(&format!(
            "{} formula{} read cells that are gone and now give #REF!: {}{}",
            notes.lost.len(),
            if notes.lost.len() == 1 { "" } else { "s" },
            shown.join(", "),
            if notes.lost.len() > 10 { ", ..." } else { "" }
        ));
    }
    if !notes.unmoved.is_empty() {
        notes.unmoved.dedup();
        edits.warnings.note(&format!(
            "not moved with the cells, so check them in Excel: {}",
            notes.unmoved.join("; ")
        ));
    }
    Ok(())
}

/// Defined names: formulas read on their own sheet when they are local to one.
fn defined_names(
    edits: &mut Edits<'_>,
    main: &str,
    list: &[Entry],
    change: &Move<'_>,
    notes: &mut Notes,
) -> Result<(), GoatError> {
    let workbook = edits.read(main)?;
    let mut changes = Vec::new();
    if let Some(names) = workbook.child(workbook.root(), Ns::X, "definedNames") {
        for node in workbook.children_named(names, Ns::X, "definedName") {
            let context = attr_u32(workbook, node, "localSheetId")
                .and_then(|i| list.get(i as usize))
                .map(|e| e.name.as_str());
            let name = workbook
                .attr(node, Ns::None, "name")
                .map_or_else(String::new, |n| n.into_owned());
            let place = || format!("the name {name}");
            if let Some(new) = formula(change, &workbook.text(node), context, &place, notes) {
                changes.push(Change::Text(node, new));
            }
        }
    }
    commit(edits, main, changes)
}

/// Pivot caches' worksheet sources: the sheet they name and the range on it.
fn pivot_sources(
    edits: &mut Edits<'_>,
    main: &str,
    change: &Move<'_>,
    notes: &mut Notes,
) -> Result<(), GoatError> {
    let caches: Vec<String> = edits
        .rels(main)?
        .all_of("pivotCacheDefinition")
        .filter(|r| !r.external)
        .map(|r| r.target.clone())
        .collect();
    for cache in caches {
        if !edits.exists(&cache) {
            continue;
        }
        let xml = edits.read(&cache)?;
        let mut changes = Vec::new();
        for source in xml
            .descendants(xml.root())
            .filter(|&n| xml.local(n) == "worksheetSource")
        {
            let Some(sheet) = xml.attr(source, Ns::None, "sheet") else {
                continue;
            };
            match change {
                Move::Rename { from, to } if same(&sheet, from) => {
                    changes.push(Change::Attr(source, "sheet", (*to).to_owned()));
                }
                Move::Remove { sheet: removed } if same(&sheet, removed) => notes.unmoved.push(
                    format!("the pivot cache {cache}, whose source sheet was deleted"),
                ),
                Move::Shift {
                    sheet: shifted,
                    rows,
                    at,
                    delta,
                } if same(&sheet, shifted) => {
                    let Some(text) = xml.attr(source, Ns::None, "ref") else {
                        continue;
                    };
                    match range_list(&text, *rows, *at, *delta) {
                        Some(new) if !new.is_empty() => {
                            changes.push(Change::Attr(source, "ref", new));
                        }
                        Some(_) => notes.unmoved.push(format!(
                            "the pivot cache {cache}, whose source cells were deleted"
                        )),
                        None => {}
                    }
                }
                _ => {}
            }
        }
        commit(edits, &cache, changes)?;
    }
    Ok(())
}

/// Moves the cells of `entry` and everything on and around the sheet that names them.
fn shift_sheet(
    edits: &mut Edits<'_>,
    entry: &Entry,
    rows: bool,
    at: u32,
    delta: i64,
    notes: &mut Notes,
) -> Result<(), GoatError> {
    let part = entry.part.clone();
    let mut changes = Vec::new();
    let xml = edits.read(&part)?;
    let root = xml.root();
    if let Some(data) = xml.child(root, Ns::X, "sheetData") {
        for row_node in xml.children_named(data, Ns::X, "row") {
            let Some(r) = attr_u32(xml, row_node, "r").and_then(|r| r.checked_sub(1)) else {
                continue;
            };
            if rows {
                match moved(r, at, delta) {
                    Some(new) if new == r => continue,
                    Some(new) if new >= 1_048_576 => {
                        return crate::package::fail(format!(
                            "row {} would be pushed past the last row of the sheet",
                            r + 1
                        ));
                    }
                    Some(new) => changes.push(Change::Attr(row_node, "r", (new + 1).to_string())),
                    None => {
                        changes.push(Change::Detach(row_node));
                        continue;
                    }
                }
            }
            let mut moved_any = false;
            for cell in xml.children_named(row_node, Ns::X, "c") {
                let Some((c, cr)) = xml.attr(cell, Ns::None, "r").and_then(|r| parse_ref(&r))
                else {
                    continue;
                };
                let (new_c, new_r) = if rows {
                    (Some(c), moved(cr, at, delta))
                } else {
                    (moved(c, at, delta), Some(cr))
                };
                match (new_c, new_r) {
                    (Some(nc), Some(nr)) if (nc, nr) == (c, cr) => {}
                    (Some(nc), Some(_)) if nc >= 16_384 => {
                        return crate::package::fail(format!(
                            "column {} would be pushed past the last column of the sheet",
                            column_name(c)
                        ));
                    }
                    (Some(nc), Some(nr)) => {
                        changes.push(Change::Attr(
                            cell,
                            "r",
                            format!("{}{}", column_name(nc), nr + 1),
                        ));
                        moved_any = true;
                    }
                    _ => {
                        changes.push(Change::Detach(cell));
                        moved_any = true;
                    }
                }
            }
            // The column span a row declares no longer holds.
            if !rows && moved_any && xml.attr(row_node, Ns::None, "spans").is_some() {
                changes.push(Change::RemoveAttr(row_node, "spans"));
            }
        }
    }
    // Ranges and cells named in the sheet's own elements.
    for node in xml.descendants(root) {
        let local = xml.local(node);
        if local == "sqref" {
            // `xm:sqref` in Excel 2010's extensions holds its list as text.
            let text = xml.text(node);
            match range_list(&text, rows, at, delta) {
                Some(new) if new.is_empty() => {
                    if let Some(owner) = xml.parent(node) {
                        changes.push(Change::Detach(owner));
                    }
                }
                Some(new) => changes.push(Change::Text(node, new)),
                None => {}
            }
            continue;
        }
        if local == "brk" {
            let parent = xml.parent(node).map(|p| xml.local(p));
            let ours = if rows {
                parent == Some("rowBreaks")
            } else {
                parent == Some("colBreaks")
            };
            if let (true, Some(id)) = (ours, attr_u32(xml, node, "id")) {
                match moved(id, at, delta) {
                    Some(new) if new == id => {}
                    Some(new) => changes.push(Change::Attr(node, "id", new.to_string())),
                    None => changes.push(Change::Detach(node)),
                }
            }
            continue;
        }
        let (attribute, gone) = match local {
            "mergeCell" | "hyperlink" | "autoFilter" | "sortState" | "sortCondition" => {
                ("ref", Gone::Detach)
            }
            // A shared formula was written out above; arrays move whole.
            "f" => ("ref", Gone::Keep),
            "dimension" => ("ref", Gone::Reset),
            "conditionalFormatting" | "dataValidation" | "protectedRange" | "ignoredError" => {
                ("sqref", Gone::Detach)
            }
            "selection" => ("sqref", Gone::Reset),
            "cellWatch" => ("r", Gone::Detach),
            _ => ("", Gone::Keep),
        };
        if !attribute.is_empty()
            && let Some(value) = xml.attr(node, Ns::None, attribute)
        {
            match range_list(&value, rows, at, delta) {
                Some(new) if !new.is_empty() => changes.push(Change::Attr(node, attribute, new)),
                Some(_) => match gone {
                    Gone::Detach => changes.push(Change::Detach(node)),
                    Gone::Reset => changes.push(Change::Attr(node, attribute, "A1".into())),
                    Gone::Keep => {}
                },
                None => {}
            }
        }
        // Single cells a view starts from.
        for name in ["activeCell", "topLeftCell"] {
            if let Some(cell) = xml.attr(node, Ns::None, name)
                && let Some((c, r)) = parse_ref(&cell)
            {
                let (nc, nr) = if rows {
                    (c, moved(r, at, delta).unwrap_or(at))
                } else {
                    (moved(c, at, delta).unwrap_or(at), r)
                };
                if (nc, nr) != (c, r) && nc < 16_384 && nr < 1_048_576 {
                    let attribute = if name == "activeCell" {
                        "activeCell"
                    } else {
                        "topLeftCell"
                    };
                    changes.push(Change::Attr(
                        node,
                        attribute,
                        format!("{}{}", column_name(nc), nr + 1),
                    ));
                }
            }
        }
        if local == "autoFilter" {
            filter_columns(xml, node, rows, at, delta, &mut changes);
        }
    }
    if !rows && let Some(cols) = xml.child(root, Ns::X, "cols") {
        for spec in xml.children_named(cols, Ns::X, "col") {
            let min = attr_u32(xml, spec, "min").unwrap_or(1).saturating_sub(1);
            let max = attr_u32(xml, spec, "max").unwrap_or(1).saturating_sub(1);
            let span = Range {
                c1: min,
                c2: max,
                r1: 0,
                r2: 0,
            };
            match moved_range(span, false, at, delta) {
                Some(r) if (r.c1, r.c2) == (min, max) => {}
                Some(r) => {
                    changes.push(Change::Attr(spec, "min", (r.c1 + 1).to_string()));
                    changes.push(Change::Attr(spec, "max", (r.c2 + 1).to_string()));
                }
                None => changes.push(Change::Detach(spec)),
            }
        }
    }
    commit(edits, &part, changes)?;
    drop_empty_lists(edits, &part)?;
    let related = related(edits, &part)?;
    for comments in &related.comments {
        move_cells_named(edits, comments, "comment", rows, at, delta)?;
    }
    for threaded in &related.threaded {
        move_cells_named(edits, threaded, "threadedComment", rows, at, delta)?;
    }
    for vml in &related.notes {
        move_notes(edits, vml, rows, at, delta, notes)?;
    }
    for drawing in &related.drawings {
        move_anchors(edits, drawing, rows, at, delta)?;
    }
    for (id, table) in &related.tables {
        move_table(edits, &part, id, table, rows, at, delta)?;
    }
    for pivot in &related.pivots {
        if !edits.exists(pivot) {
            continue;
        }
        let xml = edits.read(pivot)?;
        let mut changes = Vec::new();
        for location in xml
            .descendants(xml.root())
            .filter(|&n| xml.local(n) == "location")
        {
            let Some(text) = xml.attr(location, Ns::None, "ref") else {
                continue;
            };
            let cut = parse_range(&text).is_some_and(|r| cuts(&r, rows, at, delta));
            match range_list(&text, rows, at, delta) {
                Some(new) if !new.is_empty() && !cut => {
                    changes.push(Change::Attr(location, "ref", new));
                }
                Some(_) => notes.unmoved.push(format!(
                    "the pivot table {pivot}, whose cells the change cuts through"
                )),
                None => {}
            }
        }
        commit(edits, pivot, changes)?;
    }
    Ok(())
}

/// What happens to an element whose range is deleted whole.
enum Gone {
    Detach,
    Reset,
    Keep,
}

/// Renumbers the filtered columns of an auto filter after columns move inside it.
fn filter_columns(
    xml: &Xml,
    filter: NodeId,
    rows: bool,
    at: u32,
    delta: i64,
    changes: &mut Vec<Change>,
) {
    if rows {
        return;
    }
    let Some(range) = xml
        .attr(filter, Ns::None, "ref")
        .and_then(|r| parse_range(&r))
    else {
        return;
    };
    let Some(new) = moved_range(range, false, at, delta) else {
        return;
    };
    for column in xml
        .children(filter)
        .filter(|&c| xml.local(c) == "filterColumn")
    {
        let Some(id) = attr_u32(xml, column, "colId") else {
            continue;
        };
        match moved(range.c1 + id, at, delta) {
            Some(col) if col >= new.c1 => {
                let new_id = col - new.c1;
                if new_id != id {
                    changes.push(Change::Attr(column, "colId", new_id.to_string()));
                }
            }
            _ => changes.push(Change::Detach(column)),
        }
    }
}

/// Lists a worksheet must not hold empty: removed when their last entry went, their
/// counts set otherwise.
fn drop_empty_lists(edits: &mut Edits<'_>, part: &str) -> Result<(), GoatError> {
    let xml = edits.read(part)?;
    let mut changes = Vec::new();
    for node in xml.children(xml.root()) {
        let local = xml.local(node);
        if !matches!(
            local,
            "mergeCells"
                | "dataValidations"
                | "hyperlinks"
                | "protectedRanges"
                | "ignoredErrors"
                | "cellWatches"
                | "rowBreaks"
                | "colBreaks"
        ) {
            continue;
        }
        let count = xml.children(node).filter(|&c| xml.is_element(c)).count();
        if count == 0 {
            changes.push(Change::Detach(node));
        } else if xml
            .attr(node, Ns::None, "count")
            .is_some_and(|c| c != count.to_string())
        {
            changes.push(Change::Attr(node, "count", count.to_string()));
        }
    }
    commit(edits, part, changes)
}

/// Elements named `local` whose `ref` names one cell move with it, and go with it.
fn move_cells_named(
    edits: &mut Edits<'_>,
    part: &str,
    local: &str,
    rows: bool,
    at: u32,
    delta: i64,
) -> Result<(), GoatError> {
    if !edits.exists(part) {
        return Ok(());
    }
    let xml = edits.read(part)?;
    let mut changes = Vec::new();
    for node in xml
        .descendants(xml.root())
        .filter(|&n| xml.local(n) == local)
    {
        let Some(text) = xml.attr(node, Ns::None, "ref") else {
            continue;
        };
        match range_list(&text, rows, at, delta) {
            Some(new) if new.is_empty() => changes.push(Change::Detach(node)),
            Some(new) => changes.push(Change::Attr(node, "ref", new)),
            None => {}
        }
    }
    commit(edits, part, changes)
}

/// The legacy drawing of a sheet's notes: each note's row and column (from 0) and its
/// anchor move with its cell; notes on deleted cells go.
fn move_notes(
    edits: &mut Edits<'_>,
    part: &str,
    rows: bool,
    at: u32,
    delta: i64,
    notes: &mut Notes,
) -> Result<(), GoatError> {
    if !edits.exists(part) {
        return Ok(());
    }
    let xml = match edits.read(part) {
        Ok(xml) => xml,
        Err(_) => {
            notes.unmoved.push(format!(
                "the notes drawing {part}, which is not well-formed XML"
            ));
            return Ok(());
        }
    };
    let mut changes = Vec::new();
    for data in xml
        .descendants(xml.root())
        .filter(|&n| xml.local(n) == "ClientData")
    {
        let field = |name: &str| {
            xml.children(data)
                .find(|&c| xml.local(c) == name)
                .and_then(|n| xml.text(n).trim().parse::<u32>().ok().map(|v| (n, v)))
        };
        let (Some((row_node, row)), Some((col_node, col))) = (field("Row"), field("Column")) else {
            continue;
        };
        let (node, index) = if rows {
            (row_node, row)
        } else {
            (col_node, col)
        };
        match moved(index, at, delta) {
            Some(new) if new == index => continue,
            Some(new) => changes.push(Change::Text(node, new.to_string())),
            None => {
                // The shape holding the note goes with its cell.
                if let Some(shape) = xml.parent(data) {
                    changes.push(Change::Detach(shape));
                }
                continue;
            }
        }
        if let Some(anchor) = xml.children(data).find(|&c| xml.local(c) == "Anchor") {
            let mut values: Vec<String> = xml
                .text(anchor)
                .split(',')
                .map(|v| v.trim().to_owned())
                .collect();
            if values.len() == 8 {
                for index in if rows { [2, 6] } else { [0, 4] } {
                    if let Ok(v) = values[index].parse::<u32>() {
                        values[index] = moved(v, at, delta).unwrap_or(at).to_string();
                    }
                }
                changes.push(Change::Text(anchor, values.join(", ")));
            }
        }
    }
    commit(edits, part, changes)
}

/// Drawing anchors move with the cells they are anchored to.
fn move_anchors(
    edits: &mut Edits<'_>,
    part: &str,
    rows: bool,
    at: u32,
    delta: i64,
) -> Result<(), GoatError> {
    if !edits.exists(part) {
        return Ok(());
    }
    let xml = edits.read(part)?;
    let local = if rows { "row" } else { "col" };
    let mut changes = Vec::new();
    for marker in xml
        .descendants(xml.root())
        .filter(|&n| matches!(xml.local(n), "from" | "to"))
    {
        if let Some(node) = xml.children(marker).find(|&c| xml.local(c) == local)
            && let Ok(index) = xml.text(node).trim().parse::<u32>()
        {
            let new = moved(index, at, delta).unwrap_or(at);
            if new != index {
                changes.push(Change::Text(node, new.to_string()));
            }
        }
    }
    commit(edits, part, changes)
}

/// A table's ranges move with its cells; columns inserted inside it become new table
/// columns with headers, deleted ones leave its column list; a table deleted whole is
/// removed from the sheet.
fn move_table(
    edits: &mut Edits<'_>,
    sheet: &str,
    id: &str,
    part: &str,
    rows: bool,
    at: u32,
    delta: i64,
) -> Result<(), GoatError> {
    if !edits.exists(part) {
        return Ok(());
    }
    let xml = edits.read(part)?;
    let root = xml.root();
    let Some(range) = xml
        .attr(root, Ns::None, "ref")
        .and_then(|r| parse_range(&r))
    else {
        return Ok(());
    };
    let Some(new) = moved_range(range, rows, at, delta) else {
        // Every cell of the table is gone, and so is the table.
        let holder = edits.read(sheet)?;
        let element = holder.descendants(holder.root()).find(|&n| {
            holder.local(n) == "tablePart" && holder.attr(n, Ns::R, "id").as_deref() == Some(id)
        });
        let mut changes = Vec::new();
        changes.extend(element.map(Change::Detach));
        commit(edits, sheet, changes)?;
        drop_empty_table_parts(edits, sheet)?;
        edits.remove_rel(sheet, id)?;
        return edits.remove(part);
    };
    let header_row = xml
        .attr(root, Ns::None, "headerRowCount")
        .is_none_or(|v| v != "0");
    if rows && header_row && delta < 0 && moved(range.r1, at, delta).is_none() {
        let name = xml
            .attr(root, Ns::None, "displayName")
            .map_or_else(|| part.to_owned(), |n| n.into_owned());
        return crate::package::fail(format!(
            "row {} holds the headers of the table {name}; delete the whole table's rows or none of its header",
            range.r1 + 1
        ));
    }
    let mut changes = vec![Change::Attr(root, "ref", range_text(&new))];
    for node in xml.descendants(root) {
        if matches!(
            xml.local(node),
            "autoFilter" | "sortState" | "sortCondition"
        ) && let Some(text) = xml.attr(node, Ns::None, "ref")
            && let Some(changed) = range_list(&text, rows, at, delta)
        {
            if changed.is_empty() {
                changes.push(Change::Detach(node));
            } else {
                changes.push(Change::Attr(node, "ref", changed));
            }
        }
        if xml.local(node) == "autoFilter" {
            filter_columns(xml, node, rows, at, delta, &mut changes);
        }
    }
    let mut headers = Vec::new();
    if !rows && let Some(columns) = xml.child(root, Ns::X, "tableColumns") {
        let list: Vec<NodeId> = xml.children_named(columns, Ns::X, "tableColumn").collect();
        let names: Vec<String> = list
            .iter()
            .filter_map(|&c| xml.attr(c, Ns::None, "name").map(|n| n.into_owned()))
            .collect();
        let mut next_id = list
            .iter()
            .filter_map(|&c| attr_u32(xml, c, "id"))
            .max()
            .unwrap_or(0);
        let mut count = list.len();
        let mut added = Vec::new();
        if delta > 0 && at > range.c1 && at <= range.c2 {
            let mut number = 1;
            for offset in 0..delta as u32 {
                let name = loop {
                    let candidate = format!("Column{number}");
                    number += 1;
                    if !names.iter().any(|n| same(n, &candidate))
                        && !added
                            .iter()
                            .any(|(_, n): &(u32, String)| same(n, &candidate))
                    {
                        break candidate;
                    }
                };
                next_id += 1;
                added.push((next_id, name.clone()));
                if header_row {
                    headers.push((at + offset, new.r1, name));
                }
            }
            count += added.len();
        } else if delta < 0 {
            for (index, &column) in list.iter().enumerate() {
                let col = range.c1 + index as u32;
                if moved(col, at, delta).is_none() {
                    changes.push(Change::Detach(column));
                    count -= 1;
                }
            }
        }
        changes.push(Change::Attr(columns, "count", count.to_string()));
        commit(edits, part, changes)?;
        if !added.is_empty() {
            let position = (at - range.c1) as usize;
            let xml = edits.write(part)?;
            let before = list.get(position).copied();
            for (id, name) in added {
                let node = xml.create(&qualified(xml, "tableColumn"), Ns::X);
                xml.set_attr(node, "id", &id.to_string());
                xml.set_attr(node, "name", &name);
                match before {
                    Some(before) => xml.insert_before(before, node),
                    None => xml.append_child(columns, node),
                }
            }
        }
    } else {
        commit(edits, part, changes)?;
    }
    for (col, row, name) in headers {
        let xml = edits.write(sheet)?;
        let cell = super::sheet::cell_node(xml, col, row)?;
        super::sheet::write_text(xml, cell, &name)?;
    }
    Ok(())
}

/// `local` in the root's prefix for the SpreadsheetML namespace.
fn qualified(xml: &Xml, local: &str) -> String {
    match xml.name(xml.root()).split_once(':') {
        Some((prefix, _)) => format!("{prefix}:{local}"),
        None => local.to_owned(),
    }
}

fn drop_empty_table_parts(edits: &mut Edits<'_>, sheet: &str) -> Result<(), GoatError> {
    let xml = edits.read(sheet)?;
    let Some(parts) = xml.child(xml.root(), Ns::X, "tableParts") else {
        return Ok(());
    };
    let count = xml.children_named(parts, Ns::X, "tablePart").count();
    let change = if count == 0 {
        Change::Detach(parts)
    } else {
        Change::Attr(parts, "count", count.to_string())
    };
    commit(edits, sheet, vec![change])
}

/// Renumbers what counts sheets by position after sheets are added or deleted: names
/// local to a sheet, the active tab, and the first tab shown. `map` takes an old
/// position to its new one, or `None` for a deleted sheet, whose local names go.
pub fn renumber(
    edits: &mut Edits<'_>,
    main: &str,
    map: &dyn Fn(u32) -> Option<u32>,
    sheets: u32,
) -> Result<(), GoatError> {
    let workbook = edits.read(main)?;
    let mut changes = Vec::new();
    if let Some(names) = workbook.child(workbook.root(), Ns::X, "definedNames") {
        for node in workbook.children_named(names, Ns::X, "definedName") {
            let Some(local) = attr_u32(workbook, node, "localSheetId") else {
                continue;
            };
            match map(local) {
                Some(new) if new == local => {}
                Some(new) => changes.push(Change::Attr(node, "localSheetId", new.to_string())),
                None => changes.push(Change::Detach(node)),
            }
        }
    }
    if let Some(views) = workbook.child(workbook.root(), Ns::X, "bookViews") {
        for view in workbook.children_named(views, Ns::X, "workbookView") {
            for name in ["activeTab", "firstSheet"] {
                let Some(position) = attr_u32(workbook, view, name) else {
                    continue;
                };
                // A deleted sheet's place passes to the sheet now there.
                let new = map(position)
                    .unwrap_or(position)
                    .min(sheets.saturating_sub(1));
                if new != position {
                    let attribute = if name == "activeTab" {
                        "activeTab"
                    } else {
                        "firstSheet"
                    };
                    changes.push(Change::Attr(view, attribute, new.to_string()));
                }
            }
        }
    }
    commit(edits, main, changes)
}
