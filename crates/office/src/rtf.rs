//! Rich Text Format files read as Word documents: character and paragraph formatting,
//! fonts and colours, tables, pictures, links and other fields, footnotes, headers and
//! footers, list labels, and page setup. The parser keeps its group stack on the heap, so
//! nesting depth costs memory, never stack.

use std::collections::HashMap;

use goat_common::GoatError;

use crate::edit::{escape, escape_attr};
use crate::package::Writer;
use crate::report::Warnings;

const NAMESPACES: &str = "xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Whether `data` is an RTF file.
pub fn detect(data: &[u8]) -> bool {
    data.starts_with(b"{\\rtf")
}

/// Where the text of a group goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dest {
    /// Text of the story on top of the story stack.
    Text,
    Skip,
    FontTable,
    ColorTable,
    FieldInstruction,
    Picture,
}

#[derive(Clone, Debug, PartialEq)]
struct Char {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    font: Option<i32>,
    /// Half points.
    size: i32,
    color: usize,
    highlight: usize,
    shading: usize,
    /// Positive for superscript, negative for subscript.
    shift: i8,
    caps: bool,
    small_caps: bool,
    hidden: bool,
}

impl Default for Char {
    fn default() -> Self {
        Self {
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            font: None,
            size: 24,
            color: 0,
            highlight: 0,
            shading: 0,
            shift: 0,
            caps: false,
            small_caps: false,
            hidden: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Par {
    align: Option<&'static str>,
    left: i32,
    right: i32,
    first: i32,
    before: i32,
    after: i32,
    line: i32,
    line_multiple: bool,
    keep_next: bool,
    keep: bool,
    page_break: bool,
    in_table: bool,
    tabs: Vec<(i32, &'static str, Option<&'static str>)>,
    tab_kind: Option<&'static str>,
    tab_leader: Option<&'static str>,
    borders: Vec<(&'static str, i32)>,
    outline: Option<i32>,
}

#[derive(Clone, Debug)]
struct State {
    dest: Dest,
    chr: Char,
    par: Par,
    /// Characters to skip after `\u`.
    uc: usize,
    /// The story this group writes into, and the field it belongs to.
    story: usize,
    field: Option<usize>,
    /// The code page of the group's font.
    codepage: u32,
}

/// One table cell definition of the current row.
#[derive(Clone, Debug, Default)]
struct CellDef {
    right: i32,
    shading: usize,
    borders: Vec<&'static str>,
    merge_first: bool,
    merge_next: bool,
    vertical: Option<&'static str>,
}

#[derive(Default)]
struct Table {
    rows: Vec<(Vec<CellDef>, Vec<String>, i32)>,
}

/// A text flow: the body, a header or footer, or a footnote.
#[derive(Default)]
struct Story {
    blocks: String,
    runs: String,
    cells: Vec<String>,
    cell: String,
    table: Option<Table>,
}

struct Field {
    instruction: String,
    story: usize,
    start: usize,
}

struct Parser<'a> {
    data: &'a [u8],
    at: usize,
    stack: Vec<State>,
    stories: Vec<Story>,
    fonts: HashMap<i32, (String, u32)>,
    font_entry: (Option<i32>, String, u32),
    colors: Vec<Option<String>>,
    color: (u8, u8, u8, bool),
    default_font: i32,
    codepage: u32,
    fields: Vec<Field>,
    picture: Picture,
    media: Vec<(String, Vec<u8>)>,
    rels: Vec<(String, String, String, bool)>,
    footnotes: Vec<String>,
    /// Headers and footers: their story, `header` or `footer`, which pages they are for,
    /// their blocks, and the section (counted from 0) they belong to.
    headers: Vec<(String, &'static str, &'static str, String, usize)>,
    section: Section,
    /// Sections ended so far: the number of the current one.
    sections: usize,
    row: Vec<CellDef>,
    cell_def: CellDef,
    row_left: i32,
    next_id: u32,
    warnings: Warnings,
}

#[derive(Default)]
struct Picture {
    hex: Vec<u8>,
    kind: &'static str,
    width: i32,
    height: i32,
    goal_width: i32,
    goal_height: i32,
    scale_x: i32,
    scale_y: i32,
}

#[derive(Clone, Debug)]
struct Section {
    width: i32,
    height: i32,
    margins: [i32; 4],
    landscape: bool,
    columns: i32,
    column_gap: i32,
    header: i32,
    footer: i32,
    title_page: bool,
    kind: &'static str,
}

impl Default for Section {
    fn default() -> Self {
        Self {
            width: 12240,
            height: 15840,
            margins: [1440, 1800, 1440, 1800],
            landscape: false,
            columns: 1,
            column_gap: 720,
            header: 720,
            footer: 720,
            title_page: false,
            kind: "nextPage",
        }
    }
}

/// Reads an RTF file as a Word package, with what it could not carry over.
pub fn convert(data: &[u8]) -> Result<(Vec<u8>, Warnings), GoatError> {
    let mut parser = Parser {
        data,
        at: 0,
        stack: Vec::new(),
        stories: vec![Story::default()],
        fonts: HashMap::new(),
        font_entry: (None, String::new(), 0),
        colors: Vec::new(),
        color: (0, 0, 0, false),
        default_font: 0,
        codepage: 1252,
        fields: Vec::new(),
        picture: Picture::default(),
        media: Vec::new(),
        rels: Vec::new(),
        footnotes: Vec::new(),
        headers: Vec::new(),
        section: Section::default(),
        sections: 0,
        row: Vec::new(),
        cell_def: CellDef::default(),
        row_left: 0,
        next_id: 1,
        warnings: Warnings::default(),
    };
    parser.run()?;
    parser.finish()
}

fn cp1252(byte: u8) -> char {
    const HIGH: [u16; 32] = [
        0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD, 0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022,
        0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
    ];
    match byte {
        0x80..=0x9F => {
            char::from_u32(u32::from(HIGH[usize::from(byte - 0x80)])).unwrap_or('\u{FFFD}')
        }
        _ => char::from(byte),
    }
}

fn cp1251(byte: u8) -> char {
    const HIGH: [u16; 64] = [
        0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409,
        0x2039, 0x040A, 0x040C, 0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022,
        0x2013, 0x2014, 0xFFFD, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, 0x00A0,
        0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB,
        0x00AC, 0x00AD, 0x00AE, 0x0407, 0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6,
        0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
    ];
    match byte {
        0x80..=0xBF => {
            char::from_u32(u32::from(HIGH[usize::from(byte - 0x80)])).unwrap_or('\u{FFFD}')
        }
        0xC0..=0xFF => char::from_u32(0x0410 + u32::from(byte - 0xC0)).unwrap_or('\u{FFFD}'),
        _ => char::from(byte),
    }
}

/// The code page a font's character set gives its `\'hh` bytes: 0 for the document's own,
/// [`UNSUPPORTED`] for one this reader cannot decode.
fn charset_codepage(charset: i32) -> u32 {
    match charset {
        0 => 1252,
        204 => 1251,
        1 | 2 => 0,
        _ => UNSUPPORTED,
    }
}

const UNSUPPORTED: u32 = 1;

impl Parser<'_> {
    fn state(&self) -> Option<&State> {
        self.stack.last()
    }

    fn state_mut(&mut self) -> Option<&mut State> {
        self.stack.last_mut()
    }

    fn run(&mut self) -> Result<(), GoatError> {
        while self.at < self.data.len() {
            let byte = self.data[self.at];
            match byte {
                b'{' => {
                    self.at += 1;
                    let next = match self.stack.last() {
                        Some(state) => state.clone(),
                        None => State {
                            dest: Dest::Text,
                            chr: Char::default(),
                            par: Par::default(),
                            uc: 1,
                            story: 0,
                            field: None,
                            codepage: self.codepage,
                        },
                    };
                    pdf_host::memory::check_items(
                        self.stack.len() as u64 + 1,
                        std::mem::size_of::<State>() as u64,
                    )
                    .map_err(|shortfall| {
                        GoatError::message(format!("the RTF groups {shortfall}"))
                    })?;
                    self.stack.push(next);
                    // `{\*\name` is a destination readers may skip unless they know it.
                    if self.data.get(self.at..self.at + 2) == Some(b"\\*") {
                        self.at += 2;
                        let word = self.peek_word();
                        if !matches!(word.as_str(), "shppict" | "fldinst" | "panose")
                            && let Some(state) = self.state_mut()
                        {
                            state.dest = Dest::Skip;
                        }
                    }
                }
                b'}' => {
                    self.at += 1;
                    self.close_group()?;
                }
                b'\\' => {
                    self.at += 1;
                    self.control()?;
                }
                b'\r' | b'\n' => self.at += 1,
                _ => {
                    let start = self.at;
                    while self.at < self.data.len()
                        && !matches!(self.data[self.at], b'{' | b'}' | b'\\' | b'\r' | b'\n')
                    {
                        self.at += 1;
                    }
                    let bytes = self.data[start..self.at].to_vec();
                    self.text_bytes(&bytes);
                }
            }
        }
        Ok(())
    }

    fn peek_word(&self) -> String {
        let mut end = self.at;
        if self.data.get(end) == Some(&b'\\') {
            end += 1;
        }
        let start = end;
        while end < self.data.len() && self.data[end].is_ascii_alphabetic() {
            end += 1;
        }
        String::from_utf8_lossy(&self.data[start..end]).into_owned()
    }

    /// Bytes of text in the group's code page.
    fn text_bytes(&mut self, bytes: &[u8]) {
        let codepage = self.state().map_or(self.codepage, |s| s.codepage);
        if !matches!(codepage, 1252 | 1251)
            && bytes.iter().any(|&b| b >= 0x80)
            && self.state().is_some_and(|s| s.dest == Dest::Text)
        {
            self.warnings.note(
                "text in a code page other than Western (1252) or Cyrillic (1251) is read as Western and may show other characters",
            );
        }
        let text: String = bytes
            .iter()
            .map(|&b| match codepage {
                1251 => cp1251(b),
                _ => cp1252(b),
            })
            .collect();
        self.text(&text);
    }

    fn text(&mut self, text: &str) {
        let Some(state) = self.state().cloned() else {
            return;
        };
        match state.dest {
            Dest::Text => {
                if state.chr.hidden || text.is_empty() {
                    return;
                }
                let run = self.run_xml(
                    &state.chr,
                    &format!("<w:t xml:space=\"preserve\">{}</w:t>", escape(text)),
                );
                self.stories[state.story].runs.push_str(&run);
            }
            Dest::FontTable => {
                self.font_entry.1.push_str(text);
            }
            Dest::ColorTable => {
                for ch in text.chars() {
                    if ch == ';' {
                        let (r, g, b, set) = self.color;
                        self.colors
                            .push(set.then(|| format!("{r:02X}{g:02X}{b:02X}")));
                        self.color = (0, 0, 0, false);
                    }
                }
            }
            Dest::FieldInstruction => {
                if let Some(field) = state.field.and_then(|f| self.fields.get_mut(f)) {
                    field.instruction.push_str(text);
                }
            }
            Dest::Picture => {
                self.picture
                    .hex
                    .extend(text.bytes().filter(u8::is_ascii_hexdigit));
            }
            Dest::Skip => {}
        }
    }

    fn special(&mut self, inner: &str) {
        let Some(state) = self.state().cloned() else {
            return;
        };
        if state.dest == Dest::Text && !state.chr.hidden {
            let run = self.run_xml(&state.chr, inner);
            self.stories[state.story].runs.push_str(&run);
        }
    }

    fn run_xml(&self, chr: &Char, inner: &str) -> String {
        let mut rpr = String::new();
        if let Some((name, _)) = chr
            .font
            .or(Some(self.default_font))
            .and_then(|f| self.fonts.get(&f))
        {
            let name = escape_attr(name);
            rpr.push_str(&format!("<w:rFonts w:ascii=\"{name}\" w:hAnsi=\"{name}\" w:cs=\"{name}\" w:eastAsia=\"{name}\"/>"));
        }
        if chr.bold {
            rpr.push_str("<w:b/><w:bCs/>");
        }
        if chr.italic {
            rpr.push_str("<w:i/><w:iCs/>");
        }
        if chr.caps {
            rpr.push_str("<w:caps/>");
        }
        if chr.small_caps {
            rpr.push_str("<w:smallCaps/>");
        }
        if chr.strike {
            rpr.push_str("<w:strike/>");
        }
        if let Some(Some(hex)) = self.colors.get(chr.color) {
            rpr.push_str(&format!("<w:color w:val=\"{hex}\"/>"));
        }
        rpr.push_str(&format!(
            "<w:sz w:val=\"{}\"/><w:szCs w:val=\"{}\"/>",
            chr.size, chr.size
        ));
        if let Some(name) = highlight_name(chr.highlight, &self.colors) {
            rpr.push_str(&format!("<w:highlight w:val=\"{name}\"/>"));
        }
        if chr.underline {
            rpr.push_str("<w:u w:val=\"single\"/>");
        }
        if let Some(Some(hex)) = self.colors.get(chr.shading).filter(|_| chr.shading > 0) {
            rpr.push_str(&format!(
                "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{hex}\"/>"
            ));
        }
        match chr.shift {
            s if s > 0 => rpr.push_str("<w:vertAlign w:val=\"superscript\"/>"),
            s if s < 0 => rpr.push_str("<w:vertAlign w:val=\"subscript\"/>"),
            _ => {}
        }
        format!("<w:r><w:rPr>{rpr}</w:rPr>{inner}</w:r>")
    }

    /// A control word or symbol after its backslash.
    fn control(&mut self) -> Result<(), GoatError> {
        let Some(&first) = self.data.get(self.at) else {
            return Ok(());
        };
        if !first.is_ascii_alphabetic() {
            self.at += 1;
            match first {
                b'\'' => {
                    let hex = self.data.get(self.at..self.at + 2).unwrap_or_default();
                    self.at += hex.len();
                    if let Ok(byte) = u8::from_str_radix(&String::from_utf8_lossy(hex), 16) {
                        self.text_bytes(&[byte]);
                    }
                }
                b'~' => self.text("\u{A0}"),
                b'-' => {}
                b'_' => self.text("\u{2011}"),
                b'{' | b'}' | b'\\' => self.text(&char::from(first).to_string()),
                b'\r' | b'\n' => self.paragraph_end(),
                b'\t' => self.special("<w:tab/>"),
                _ => {}
            }
            return Ok(());
        }
        let start = self.at;
        while self.at < self.data.len() && self.data[self.at].is_ascii_alphabetic() {
            self.at += 1;
        }
        let word = String::from_utf8_lossy(&self.data[start..self.at]).into_owned();
        let number_start = self.at;
        if self.data.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        while self.at < self.data.len() && self.data[self.at].is_ascii_digit() {
            self.at += 1;
        }
        let parameter: Option<i32> = std::str::from_utf8(&self.data[number_start..self.at])
            .ok()
            .and_then(|n| n.parse::<i64>().ok())
            .map(|n| n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
        if self.data.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
        self.word(&word, parameter)
    }

    fn word(&mut self, word: &str, parameter: Option<i32>) -> Result<(), GoatError> {
        let n = parameter.unwrap_or(1);
        let on = parameter != Some(0);
        let Some(state) = self.stack.last_mut() else {
            return Ok(());
        };
        match word {
            // Destinations.
            "fonttbl" => state.dest = Dest::FontTable,
            "colortbl" => {
                state.dest = Dest::ColorTable;
                self.colors.clear();
            }
            "stylesheet" | "info" | "listtable" | "listoverridetable" | "rsidtbl" | "generator"
            | "xmlnstbl" | "themedata" | "colorschememapping" | "latentstyles" | "datastore"
            | "pgdsctbl" | "mmathPr" | "revtbl" | "filetbl" | "objdata" | "nonshppict"
            | "bkmkstart" | "bkmkend" | "xe" | "tc" | "txe" | "datafield" | "fldtype"
            | "wgrffmtfilter" | "pnseclvl" | "userprops" | "docvar" | "template" | "operator"
            | "author" | "title" | "company" | "fchars" | "lchars" | "keycode" | "falt"
            | "fontemb" | "fontfile" => {
                state.dest = Dest::Skip;
            }
            "annotation" | "atnid" | "atnauthor" | "atrfstart" | "atrfend" => {
                state.dest = Dest::Skip;
                self.warnings.note("comments are not drawn");
            }
            "shp" | "shpinst" | "do" => {
                state.dest = Dest::Skip;
                self.warnings.note("drawing shapes are not drawn");
            }
            "pict" => {
                state.dest = Dest::Picture;
                self.picture = Picture {
                    scale_x: 100,
                    scale_y: 100,
                    ..Picture::default()
                };
            }
            "pngblip" => self.picture.kind = "png",
            "jpegblip" => self.picture.kind = "jpeg",
            "wmetafile" | "emfblip" | "macpict" | "pmmetafile" | "dibitmap" | "wbitmap" => {
                self.picture.kind = "other"
            }
            "picw" => self.picture.width = n,
            "pich" => self.picture.height = n,
            "picwgoal" => self.picture.goal_width = n,
            "pichgoal" => self.picture.goal_height = n,
            "picscalex" => self.picture.scale_x = n,
            "picscaley" => self.picture.scale_y = n,
            "bin" => {
                let length = usize::try_from(n).unwrap_or(0);
                let end = self.at.saturating_add(length).min(self.data.len());
                if self.state().is_some_and(|s| s.dest == Dest::Picture) {
                    let hex: String = self.data[self.at..end]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    self.picture.hex.extend(hex.bytes());
                }
                self.at = end;
            }
            "field" => {
                let story = state.story;
                let start = self.stories[story].runs.len();
                self.fields.push(Field {
                    instruction: String::new(),
                    story,
                    start,
                });
                let field = self.fields.len() - 1;
                if let Some(state) = self.state_mut() {
                    state.field = Some(field);
                }
            }
            "fldinst" => state.dest = Dest::FieldInstruction,
            "fldrslt" => state.dest = Dest::Text,
            "footnote" => {
                let parent = state.story;
                self.stories.push(Story::default());
                let story = self.stories.len() - 1;
                if let Some(state) = self.state_mut() {
                    state.story = story;
                    state.dest = Dest::Text;
                    state.par = Par::default();
                }
                let id = self.footnotes.len() + 1;
                let reference = format!(
                    "<w:r><w:rPr><w:vertAlign w:val=\"superscript\"/></w:rPr><w:footnoteReference w:id=\"{id}\"/></w:r>"
                );
                self.stories[parent].runs.push_str(&reference);
                self.footnotes.push(String::new());
            }
            "chftn" => {
                // The note's own number, in the note.
                if state.story != 0 {
                    self.special("<w:footnoteRef/>");
                }
            }
            "header" | "headerr" | "headerl" | "headerf" | "footer" | "footerr" | "footerl"
            | "footerf" => {
                self.stories.push(Story::default());
                let story = self.stories.len() - 1;
                if let Some(state) = self.state_mut() {
                    state.story = story;
                    state.dest = Dest::Text;
                    state.par = Par::default();
                }
                let kind = match word.chars().last() {
                    Some('l') => "even",
                    Some('f') => "first",
                    _ => "default",
                };
                let which = if word.starts_with("header") {
                    "header"
                } else {
                    "footer"
                };
                self.headers
                    .push((story.to_string(), which, kind, String::new(), self.sections));
            }
            "listtext" | "pntext" => state.dest = Dest::Text,
            "result" | "shppict" => state.dest = Dest::Text,
            "object" => {}
            // Fonts and colours.
            "f" => match state.dest {
                Dest::FontTable => self.font_entry = (Some(n), String::new(), 0),
                _ => {
                    state.chr.font = Some(n);
                    if let Some((_, codepage)) = self.fonts.get(&n)
                        && *codepage != 0
                    {
                        state.codepage = *codepage;
                    }
                }
            },
            "fcharset" => {
                if state.dest == Dest::FontTable {
                    self.font_entry.2 = charset_codepage(n);
                }
            }
            "deff" => self.default_font = n,
            "ansicpg" => {
                self.codepage = u32::try_from(n).unwrap_or(1252);
                state.codepage = self.codepage;
            }
            "red" => self.color = (n.clamp(0, 255) as u8, self.color.1, self.color.2, true),
            "green" => self.color = (self.color.0, n.clamp(0, 255) as u8, self.color.2, true),
            "blue" => self.color = (self.color.0, self.color.1, n.clamp(0, 255) as u8, true),
            // Character formatting.
            "plain" => state.chr = Char::default(),
            "b" => state.chr.bold = on,
            "i" => state.chr.italic = on,
            "ul" | "uld" | "uldb" | "uldash" | "ulth" | "ulw" | "ulwave" | "uldashd" => {
                state.chr.underline = on
            }
            "ulnone" => state.chr.underline = false,
            "strike" | "striked" => state.chr.strike = on,
            "fs" => state.chr.size = n.max(1),
            "cf" => state.chr.color = usize::try_from(n).unwrap_or(0),
            "highlight" => state.chr.highlight = usize::try_from(n).unwrap_or(0),
            "cb" | "chcbpat" => state.chr.shading = usize::try_from(n).unwrap_or(0),
            "super" => state.chr.shift = 1,
            "sub" => state.chr.shift = -1,
            "nosupersub" => state.chr.shift = 0,
            "up" => state.chr.shift = i8::from(n != 0),
            "dn" => state.chr.shift = -i8::from(n != 0),
            "caps" => state.chr.caps = on,
            "scaps" => state.chr.small_caps = on,
            "v" => state.chr.hidden = on,
            "uc" => state.uc = usize::try_from(n).unwrap_or(1),
            "u" => {
                let code = if n < 0 { n + 65536 } else { n };
                let skip = state.uc;
                let ch =
                    char::from_u32(u32::try_from(code).unwrap_or(0xFFFD)).unwrap_or('\u{FFFD}');
                self.text(&ch.to_string());
                self.skip_fallback(skip);
            }
            // Paragraph formatting.
            "pard" => {
                let in_table = false;
                state.par = Par {
                    in_table,
                    ..Par::default()
                };
            }
            "ql" => state.par.align = Some("left"),
            "qc" => state.par.align = Some("center"),
            "qr" => state.par.align = Some("right"),
            "qj" | "qd" => state.par.align = Some("both"),
            "li" | "lin" => state.par.left = n,
            "ri" | "rin" => state.par.right = n,
            "fi" => state.par.first = n,
            "sb" => state.par.before = n,
            "sa" => state.par.after = n,
            "sl" => state.par.line = n,
            "slmult" => state.par.line_multiple = n == 1,
            "keepn" => state.par.keep_next = true,
            "keep" => state.par.keep = true,
            "pagebb" => state.par.page_break = true,
            "intbl" => state.par.in_table = true,
            "outlinelevel" => state.par.outline = Some(n),
            "tqr" => state.par.tab_kind = Some("right"),
            "tqc" => state.par.tab_kind = Some("center"),
            "tqdec" => state.par.tab_kind = Some("decimal"),
            "tldot" => state.par.tab_leader = Some("dot"),
            "tlhyph" => state.par.tab_leader = Some("hyphen"),
            "tlul" | "tlth" => state.par.tab_leader = Some("underscore"),
            "tx" | "tb" => {
                let kind = state.par.tab_kind.take().unwrap_or("left");
                let leader = state.par.tab_leader.take();
                state.par.tabs.push((n, kind, leader));
            }
            "brdrt" => state.par.borders.push(("top", 4)),
            "brdrb" => state.par.borders.push(("bottom", 4)),
            "brdrl" => state.par.borders.push(("left", 4)),
            "brdrr" => state.par.borders.push(("right", 4)),
            "brdrw" => {
                if let Some(last) = state.par.borders.last_mut() {
                    last.1 = (n / 2).max(2);
                }
            }
            // Breaks and special characters.
            "par" => self.paragraph_end(),
            "line" => self.special("<w:br/>"),
            "tab" => self.special("<w:tab/>"),
            "page" => self.special("<w:br w:type=\"page\"/>"),
            "column" => self.special("<w:br w:type=\"column\"/>"),
            "sect" => self.section_end(),
            "emdash" => self.text("\u{2014}"),
            "endash" => self.text("\u{2013}"),
            "bullet" => self.text("\u{2022}"),
            "lquote" => self.text("\u{2018}"),
            "rquote" => self.text("\u{2019}"),
            "ldblquote" => self.text("\u{201C}"),
            "rdblquote" => self.text("\u{201D}"),
            "emspace" => self.text("\u{2003}"),
            "enspace" => self.text("\u{2002}"),
            "qmspace" => self.text("\u{2005}"),
            // Tables.
            "trowd" => {
                self.row.clear();
                self.cell_def = CellDef::default();
                self.row_left = 0;
            }
            "trleft" => self.row_left = n,
            "cellx" => {
                let mut def = std::mem::take(&mut self.cell_def);
                def.right = n;
                self.row.push(def);
            }
            "clcbpat" => self.cell_def.shading = usize::try_from(n).unwrap_or(0),
            "clbrdrt" => self.cell_def.borders.push("top"),
            "clbrdrb" => self.cell_def.borders.push("bottom"),
            "clbrdrl" => self.cell_def.borders.push("left"),
            "clbrdrr" => self.cell_def.borders.push("right"),
            "clvmgf" => self.cell_def.merge_first = true,
            "clvmrg" => self.cell_def.merge_next = true,
            "clvertalc" => self.cell_def.vertical = Some("center"),
            "clvertalb" => self.cell_def.vertical = Some("bottom"),
            "cell" => self.cell_end(),
            "row" => self.row_end(),
            // A nested table's cells read as paragraphs of the outer cell.
            "nestcell" => self.paragraph_end(),
            "nestrow" => {}
            "itap" => state.par.in_table = n > 0,
            // Page and section setup.
            "paperw" | "pgwsxn" => self.section.width = n,
            "paperh" | "pghsxn" => self.section.height = n,
            "margl" | "marglsxn" => self.section.margins[3] = n,
            "margr" | "margrsxn" => self.section.margins[1] = n,
            "margt" | "margtsxn" => self.section.margins[0] = n,
            "margb" | "margbsxn" => self.section.margins[2] = n,
            "landscape" | "lndscpsxn" => self.section.landscape = true,
            "cols" => self.section.columns = n.max(1),
            "colsx" => self.section.column_gap = n,
            "headery" => self.section.header = n,
            "footery" => self.section.footer = n,
            "titlepg" => self.section.title_page = true,
            "sbknone" => self.section.kind = "continuous",
            "sbkpage" => self.section.kind = "nextPage",
            "sbkcol" => self.section.kind = "nextColumn",
            "sbkeven" => self.section.kind = "evenPage",
            "sbkodd" => self.section.kind = "oddPage",
            _ => {}
        }
        Ok(())
    }

    /// Skips the `count` fallback characters after `\u`: plain bytes, `\'hh`, or a
    /// control word each count as one.
    fn skip_fallback(&mut self, count: usize) {
        for _ in 0..count {
            match self.data.get(self.at) {
                Some(b'\\') => {
                    if self.data.get(self.at + 1) == Some(&b'\'') {
                        self.at += 4;
                    } else if self
                        .data
                        .get(self.at + 1)
                        .is_some_and(u8::is_ascii_alphabetic)
                    {
                        // A control word ends the fallback without being skipped.
                        return;
                    } else {
                        self.at += 2;
                    }
                }
                Some(b'{') | Some(b'}') | None => return,
                Some(_) => self.at += 1,
            }
        }
    }

    fn paragraph_xml(&self, par: &Par, runs: &str) -> String {
        let mut ppr = String::new();
        if par.keep_next {
            ppr.push_str("<w:keepNext/>");
        }
        if par.keep {
            ppr.push_str("<w:keepLines/>");
        }
        if par.page_break {
            ppr.push_str("<w:pageBreakBefore/>");
        }
        if !par.borders.is_empty() {
            ppr.push_str("<w:pBdr>");
            for side in ["top", "left", "bottom", "right"] {
                if let Some((_, size)) = par.borders.iter().find(|(s, _)| *s == side) {
                    ppr.push_str(&format!("<w:{side} w:val=\"single\" w:sz=\"{size}\" w:space=\"1\" w:color=\"auto\"/>"));
                }
            }
            ppr.push_str("</w:pBdr>");
        }
        if !par.tabs.is_empty() {
            ppr.push_str("<w:tabs>");
            for (position, kind, leader) in &par.tabs {
                let leader = leader
                    .map(|l| format!(" w:leader=\"{l}\""))
                    .unwrap_or_default();
                ppr.push_str(&format!(
                    "<w:tab w:val=\"{kind}\"{leader} w:pos=\"{position}\"/>"
                ));
            }
            ppr.push_str("</w:tabs>");
        }
        let mut spacing = format!(
            " w:before=\"{}\" w:after=\"{}\"",
            par.before.max(0),
            par.after.max(0)
        );
        if par.line != 0 {
            if par.line_multiple {
                spacing.push_str(&format!(
                    " w:line=\"{}\" w:lineRule=\"auto\"",
                    par.line.abs()
                ));
            } else if par.line < 0 {
                spacing.push_str(&format!(" w:line=\"{}\" w:lineRule=\"exact\"", -par.line));
            } else {
                spacing.push_str(&format!(" w:line=\"{}\" w:lineRule=\"atLeast\"", par.line));
            }
        }
        ppr.push_str(&format!("<w:spacing{spacing}/>"));
        if par.left != 0 || par.right != 0 || par.first != 0 {
            let first = if par.first < 0 {
                format!(" w:hanging=\"{}\"", -par.first)
            } else {
                format!(" w:firstLine=\"{}\"", par.first)
            };
            ppr.push_str(&format!(
                "<w:ind w:left=\"{}\" w:right=\"{}\"{first}/>",
                par.left, par.right
            ));
        }
        if let Some(align) = par.align {
            ppr.push_str(&format!("<w:jc w:val=\"{align}\"/>"));
        }
        if let Some(level) = par.outline {
            ppr.push_str(&format!("<w:outlineLvl w:val=\"{}\"/>", level.clamp(0, 8)));
        }
        format!("<w:p><w:pPr>{ppr}</w:pPr>{runs}</w:p>")
    }

    fn paragraph_end(&mut self) {
        let Some(state) = self.state().cloned() else {
            return;
        };
        if state.dest != Dest::Text {
            return;
        }
        let story = state.story;
        let runs = std::mem::take(&mut self.stories[story].runs);
        let paragraph = self.paragraph_xml(&state.par, &runs);
        if state.par.in_table {
            self.stories[story].cell.push_str(&paragraph);
        } else {
            self.close_table(story);
            self.stories[story].blocks.push_str(&paragraph);
        }
    }

    fn cell_end(&mut self) {
        let Some(state) = self.state().cloned() else {
            return;
        };
        let story = state.story;
        let runs = std::mem::take(&mut self.stories[story].runs);
        if !runs.is_empty() {
            let paragraph = self.paragraph_xml(&state.par, &runs);
            self.stories[story].cell.push_str(&paragraph);
        }
        let mut cell = std::mem::take(&mut self.stories[story].cell);
        if cell.is_empty() {
            cell.push_str("<w:p/>");
        }
        self.stories[story].cells.push(cell);
    }

    fn row_end(&mut self) {
        let Some(story) = self.state().map(|s| s.story) else {
            return;
        };
        let cells = std::mem::take(&mut self.stories[story].cells);
        let defs = self.row.clone();
        let left = self.row_left;
        self.stories[story]
            .table
            .get_or_insert_with(Table::default)
            .rows
            .push((defs, cells, left));
    }

    /// Writes out the story's open table, on a common grid of every row's cell edges.
    fn close_table(&mut self, story: usize) {
        let Some(table) = self.stories[story].table.take() else {
            return;
        };
        let mut edges: Vec<i32> = table
            .rows
            .iter()
            .flat_map(|(defs, _, left)| std::iter::once(*left).chain(defs.iter().map(|d| d.right)))
            .collect();
        edges.sort_unstable();
        edges.dedup();
        let mut out = String::from(
            "<w:tbl><w:tblPr><w:tblW w:w=\"0\" w:type=\"auto\"/><w:tblLayout w:type=\"fixed\"/></w:tblPr><w:tblGrid>",
        );
        for pair in edges.windows(2) {
            out.push_str(&format!(
                "<w:gridCol w:w=\"{}\"/>",
                (pair[1] - pair[0]).max(1)
            ));
        }
        out.push_str("</w:tblGrid>");
        for (defs, cells, left) in &table.rows {
            out.push_str("<w:tr>");
            let mut previous = *left;
            for (index, cell) in cells.iter().enumerate() {
                let def = defs.get(index).cloned().unwrap_or_else(|| CellDef {
                    right: previous + 1440,
                    ..CellDef::default()
                });
                let span = edges
                    .iter()
                    .filter(|&&e| e > previous && e <= def.right)
                    .count()
                    .max(1);
                let mut tcpr = format!(
                    "<w:tcW w:w=\"{}\" w:type=\"dxa\"/>",
                    (def.right - previous).max(1)
                );
                if span > 1 {
                    tcpr.push_str(&format!("<w:gridSpan w:val=\"{span}\"/>"));
                }
                if def.merge_first {
                    tcpr.push_str("<w:vMerge w:val=\"restart\"/>");
                } else if def.merge_next {
                    tcpr.push_str("<w:vMerge/>");
                }
                if !def.borders.is_empty() {
                    tcpr.push_str("<w:tcBorders>");
                    for side in ["top", "left", "bottom", "right"] {
                        if def.borders.contains(&side) {
                            tcpr.push_str(&format!("<w:{side} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>"));
                        }
                    }
                    tcpr.push_str("</w:tcBorders>");
                }
                if let Some(Some(hex)) = self.colors.get(def.shading).filter(|_| def.shading > 0) {
                    tcpr.push_str(&format!(
                        "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{hex}\"/>"
                    ));
                }
                if let Some(vertical) = def.vertical {
                    tcpr.push_str(&format!("<w:vAlign w:val=\"{vertical}\"/>"));
                }
                out.push_str(&format!("<w:tc><w:tcPr>{tcpr}</w:tcPr>{cell}</w:tc>"));
                previous = def.right;
            }
            out.push_str("</w:tr>");
        }
        out.push_str("</w:tbl>");
        self.stories[story].blocks.push_str(&out);
    }

    /// The current section's properties, with the headers and footers it defines; a
    /// section that defines none keeps the previous section's, as Word reads RTF.
    fn section_properties(&self) -> String {
        let s = &self.section;
        let mut refs = String::new();
        for (index, (_, which, kind, _, section)) in self.headers.iter().enumerate() {
            if *section == self.sections {
                refs.push_str(&format!(
                    "<w:{which}Reference w:type=\"{kind}\" r:id=\"rIdH{}\"/>",
                    index + 1
                ));
            }
        }
        let kind = if s.kind == "nextPage" {
            String::new()
        } else {
            format!("<w:type w:val=\"{}\"/>", s.kind)
        };
        let orient = if s.landscape {
            " w:orient=\"landscape\""
        } else {
            ""
        };
        let cols = if s.columns > 1 {
            format!(
                "<w:cols w:num=\"{}\" w:space=\"{}\"/>",
                s.columns, s.column_gap
            )
        } else {
            String::new()
        };
        let title = if s.title_page { "<w:titlePg/>" } else { "" };
        format!(
            "<w:sectPr>{refs}{kind}<w:pgSz w:w=\"{}\" w:h=\"{}\"{orient}/><w:pgMar w:top=\"{}\" w:right=\"{}\" w:bottom=\"{}\" w:left=\"{}\" w:header=\"{}\" w:footer=\"{}\" w:gutter=\"0\"/>{cols}{title}</w:sectPr>",
            s.width.max(1),
            s.height.max(1),
            s.margins[0],
            s.margins[1],
            s.margins[2],
            s.margins[3],
            s.header,
            s.footer
        )
    }

    fn section_end(&mut self) {
        let Some(story) = self.state().map(|s| s.story) else {
            return;
        };
        if story != 0 {
            return;
        }
        let runs = std::mem::take(&mut self.stories[0].runs);
        self.close_table(0);
        let properties = self.section_properties();
        let paragraph = format!("<w:p><w:pPr>{properties}</w:pPr>{runs}</w:p>");
        self.stories[0].blocks.push_str(&paragraph);
        self.sections += 1;
    }

    fn close_group(&mut self) -> Result<(), GoatError> {
        let Some(closed) = self.stack.pop() else {
            return Ok(());
        };
        let parent = self.stack.last().cloned();
        match closed.dest {
            Dest::FontTable => {
                if let (Some(index), name) = (
                    self.font_entry.0,
                    self.font_entry
                        .1
                        .trim()
                        .trim_end_matches(';')
                        .trim()
                        .to_owned(),
                ) && !name.is_empty()
                {
                    let codepage = self.font_entry.2;
                    self.fonts.insert(index, (name, codepage));
                    self.font_entry = (None, String::new(), 0);
                }
            }
            Dest::Picture if parent.as_ref().is_none_or(|p| p.dest != Dest::Picture) => {
                self.picture_end(&closed)
            }
            _ => {}
        }
        // A story's group ends: a footnote or header is complete.
        if closed.story != 0 && parent.as_ref().is_none_or(|p| p.story != closed.story) {
            let story = closed.story;
            let runs = std::mem::take(&mut self.stories[story].runs);
            if !runs.is_empty() {
                let paragraph = self.paragraph_xml(&closed.par, &runs);
                self.stories[story].blocks.push_str(&paragraph);
            }
            self.close_table(story);
            let blocks = std::mem::take(&mut self.stories[story].blocks);
            let blocks = if blocks.is_empty() {
                "<w:p/>".to_owned()
            } else {
                blocks
            };
            if let Some(header) = self.headers.iter_mut().find(|h| h.0 == story.to_string()) {
                header.3 = blocks;
            } else if let Some(note) = self.footnotes.iter_mut().rev().find(|n| n.is_empty()) {
                *note = blocks;
            }
        }
        // A field's group ends: its result becomes a link or a field.
        if let Some(field) = closed.field
            && parent.as_ref().is_none_or(|p| p.field != Some(field))
        {
            self.field_end(field);
        }
        Ok(())
    }

    fn field_end(&mut self, index: usize) {
        let Some(field) = self.fields.get(index) else {
            return;
        };
        let instruction = field.instruction.trim().to_owned();
        let story = field.story;
        let start = field.start.min(self.stories[story].runs.len());
        let result = self.stories[story].runs.split_off(start);
        let mut words = instruction.split_whitespace();
        let name = words.next().unwrap_or("").to_ascii_uppercase();
        let wrapped = match name.as_str() {
            "HYPERLINK" => {
                let rest: Vec<&str> = words.collect();
                let target = instruction
                    .split('"')
                    .nth(1)
                    .map(str::to_owned)
                    .or_else(|| rest.first().map(|s| (*s).to_owned()))
                    .unwrap_or_default();
                if let Some(anchor) = instruction
                    .split("\\l")
                    .nth(1)
                    .and_then(|a| a.split('"').nth(1))
                {
                    format!(
                        "<w:hyperlink w:anchor=\"{}\">{result}</w:hyperlink>",
                        escape_attr(anchor)
                    )
                } else if target.is_empty() {
                    result
                } else {
                    let id = format!("rIdL{}", self.rels.len() + 1);
                    self.rels
                        .push((id.clone(), "hyperlink".into(), target, true));
                    format!("<w:hyperlink r:id=\"{id}\">{result}</w:hyperlink>")
                }
            }
            "PAGE" | "NUMPAGES" | "SECTIONPAGES" => {
                format!("<w:fldSimple w:instr=\" {name} \">{result}</w:fldSimple>")
            }
            _ => result,
        };
        self.stories[story].runs.push_str(&wrapped);
    }

    fn picture_end(&mut self, state: &State) {
        let hex = std::mem::take(&mut self.picture.hex);
        let bytes: Vec<u8> = hex
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect();
        let extension = match pdf_codec::detect_format(&bytes) {
            Some(pdf_codec::ImageFormat::Png) => "png",
            Some(pdf_codec::ImageFormat::Jpeg) => "jpeg",
            Some(pdf_codec::ImageFormat::Gif) => "gif",
            Some(pdf_codec::ImageFormat::Bmp) => "bmp",
            Some(pdf_codec::ImageFormat::Tiff) => "tiff",
            _ => {
                self.warnings
                    .note("a picture in a Windows or Mac metafile format is not drawn");
                return;
            }
        };
        let picture = &self.picture;
        // Twips: the goal size, else the pixel size at 96 per inch, scaled.
        let width = if picture.goal_width > 0 {
            picture.goal_width
        } else {
            picture.width * 15
        };
        let height = if picture.goal_height > 0 {
            picture.goal_height
        } else {
            picture.height * 15
        };
        let cx = i64::from(width) * i64::from(picture.scale_x.max(1)) / 100 * 635;
        let cy = i64::from(height) * i64::from(picture.scale_y.max(1)) / 100 * 635;
        let (cx, cy) = if cx <= 0 || cy <= 0 {
            (914_400, 914_400)
        } else {
            (cx, cy)
        };
        let name = format!("media/image{}.{extension}", self.media.len() + 1);
        self.media.push((name.clone(), bytes));
        let rid = format!("rIdP{}", self.media.len());
        self.rels.push((rid.clone(), "image".into(), name, false));
        let id = self.next_id;
        self.next_id += 1;
        let drawing = format!(
            "<w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:docPr id=\"{id}\" name=\"Picture {id}\"/><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:nvPicPr><pic:cNvPr id=\"{id}\" name=\"Picture {id}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing>"
        );
        let run = self.run_xml(&state.chr, &drawing);
        self.stories[state.story].runs.push_str(&run);
    }

    fn finish(mut self) -> Result<(Vec<u8>, Warnings), GoatError> {
        // Text after the last paragraph mark is a paragraph of its own.
        if !self.stories[0].runs.is_empty() {
            let runs = std::mem::take(&mut self.stories[0].runs);
            let paragraph = self.paragraph_xml(&Par::default(), &runs);
            self.close_table(0);
            self.stories[0].blocks.push_str(&paragraph);
        }
        self.close_table(0);
        let body = std::mem::take(&mut self.stories[0].blocks);
        let section = self.section_properties();
        let document = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document {NAMESPACES}><w:body>{body}{section}</w:body></w:document>"
        );
        let mut rels = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdS\" Type=\"{REL}/styles\" Target=\"styles.xml\"/>"
        );
        for (id, kind, target, external) in &self.rels {
            let mode = if *external {
                " TargetMode=\"External\""
            } else {
                ""
            };
            rels.push_str(&format!(
                "<Relationship Id=\"{id}\" Type=\"{REL}/{kind}\" Target=\"{}\"{mode}/>",
                escape_attr(target)
            ));
        }
        let mut types = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/>",
        );
        for extension in ["png", "jpeg", "gif", "bmp", "tiff"] {
            types.push_str(&format!(
                "<Default Extension=\"{extension}\" ContentType=\"image/{extension}\"/>"
            ));
        }
        types.push_str("<Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/><Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/>");
        let mut zip = Writer::new();
        for (index, (_, which, _, blocks, _)) in self.headers.iter().enumerate() {
            let n = index + 1;
            let tag = if *which == "header" { "hdr" } else { "ftr" };
            let name = format!("{which}{n}.xml");
            rels.push_str(&format!(
                "<Relationship Id=\"rIdH{n}\" Type=\"{REL}/{which}\" Target=\"{name}\"/>"
            ));
            types.push_str(&format!(
                "<Override PartName=\"/word/{name}\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.{which}+xml\"/>"
            ));
            zip.add(
                &format!("word/{name}"),
                format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:{tag} {NAMESPACES}>{blocks}</w:{tag}>").as_bytes(),
            );
        }
        if !self.footnotes.is_empty() {
            rels.push_str(&format!(
                "<Relationship Id=\"rIdF\" Type=\"{REL}/footnotes\" Target=\"footnotes.xml\"/>"
            ));
            types.push_str("<Override PartName=\"/word/footnotes.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml\"/>");
            let mut notes = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:footnotes {NAMESPACES}><w:footnote w:type=\"separator\" w:id=\"-1\"><w:p><w:r><w:separator/></w:r></w:p></w:footnote><w:footnote w:type=\"continuationSeparator\" w:id=\"0\"><w:p><w:r><w:continuationSeparator/></w:r></w:p></w:footnote>"
            );
            for (index, blocks) in self.footnotes.iter().enumerate() {
                let blocks = if blocks.is_empty() { "<w:p/>" } else { blocks };
                notes.push_str(&format!(
                    "<w:footnote w:id=\"{}\">{blocks}</w:footnote>",
                    index + 1
                ));
            }
            notes.push_str("</w:footnotes>");
            zip.add("word/footnotes.xml", notes.as_bytes());
        }
        rels.push_str("</Relationships>");
        types.push_str("</Types>");
        let default_font = self
            .fonts
            .get(&self.default_font)
            .map(|(name, _)| escape_attr(name))
            .unwrap_or_else(|| "Times New Roman".into());
        let styles = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii=\"{default_font}\" w:hAnsi=\"{default_font}\" w:cs=\"{default_font}\"/><w:sz w:val=\"24\"/></w:rPr></w:rPrDefault><w:pPrDefault><w:pPr/></w:pPrDefault></w:docDefaults><w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/></w:style></w:styles>"
        );
        zip.add("[Content_Types].xml", types.as_bytes());
        zip.add(
            "_rels/.rels",
            format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{REL}/officeDocument\" Target=\"word/document.xml\"/></Relationships>").as_bytes(),
        );
        zip.add("word/document.xml", document.as_bytes());
        zip.add("word/_rels/document.xml.rels", rels.as_bytes());
        zip.add("word/styles.xml", styles.as_bytes());
        for (name, bytes) in &self.media {
            zip.add(&format!("word/{name}"), bytes);
        }
        Ok((zip.finish(), self.warnings))
    }
}

/// The Word highlight colour nearest a colour table entry.
fn highlight_name(index: usize, colors: &[Option<String>]) -> Option<&'static str> {
    if index == 0 {
        return None;
    }
    let hex = colors.get(index)?.as_ref()?;
    let value = u32::from_str_radix(hex, 16).ok()?;
    let (r, g, b) = (
        (value >> 16) as i32,
        ((value >> 8) & 0xFF) as i32,
        (value & 0xFF) as i32,
    );
    const NAMES: [(&str, i32, i32, i32); 16] = [
        ("yellow", 255, 255, 0),
        ("green", 0, 255, 0),
        ("cyan", 0, 255, 255),
        ("magenta", 255, 0, 255),
        ("blue", 0, 0, 255),
        ("red", 255, 0, 0),
        ("darkBlue", 0, 0, 128),
        ("darkCyan", 0, 128, 128),
        ("darkGreen", 0, 128, 0),
        ("darkMagenta", 128, 0, 128),
        ("darkRed", 128, 0, 0),
        ("darkYellow", 128, 128, 0),
        ("darkGray", 128, 128, 128),
        ("lightGray", 192, 192, 192),
        ("black", 0, 0, 0),
        ("white", 255, 255, 255),
    ];
    NAMES
        .iter()
        .min_by_key(|(_, nr, ng, nb)| (r - nr).pow(2) + (g - ng).pow(2) + (b - nb).pow(2))
        .map(|(name, ..)| *name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_pages_decode_their_upper_halves() {
        assert_eq!(cp1252(0x93), '\u{201C}');
        assert_eq!(cp1252(0xE9), 'é');
        assert_eq!(cp1251(0xC0), 'А');
        assert_eq!(cp1251(0xFF), 'я');
        assert_eq!(cp1251(0xB9), '№');
    }
}
