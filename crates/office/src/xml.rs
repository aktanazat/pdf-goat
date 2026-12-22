//! XML parts: a pull tokenizer over the part's text, a tree that keeps everything it reads
//! (comments, processing instructions, unknown elements, the original spelling of each
//! attribute value), and a serializer that writes the tree back.
//!
//! Documents that declare a DTD are refused, so no entity is ever expanded beyond the five
//! predefined ones and character references.

use std::borrow::Cow;
use std::fmt::Write as _;

use memchr::{memchr, memchr2};

/// A part's XML could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError(pub String);

impl std::fmt::Display for XmlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for XmlError {}

fn error<T>(message: impl Into<String>) -> Result<T, XmlError> {
    Err(XmlError(message.into()))
}

/// The namespaces Office formats use, recognized by URI whatever prefix a file gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ns {
    None,
    Xml,
    W,
    R,
    A,
    P,
    X,
    Wp,
    Pic,
    C,
    Cx,
    Xdr,
    Dgm,
    Dsp,
    M,
    Mc,
    Wps,
    Wpg,
    Wpc,
    W14,
    V,
    O,
    W10,
    X14,
    A14,
    Rel,
    Ct,
    Office,
    Style,
    Text,
    Table,
    Draw,
    Fo,
    Svg,
    Presentation,
    Xlink,
    Number,
    Manifest,
    /// Dublin Core and the package core properties.
    Dc,
    Cp,
    Other,
}

fn namespace(uri: &str) -> Ns {
    match uri {
        "http://www.w3.org/XML/1998/namespace" => Ns::Xml,
        "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
        | "http://purl.oclc.org/ooxml/wordprocessingml/main" => Ns::W,
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships" => Ns::R,
        "http://schemas.openxmlformats.org/drawingml/2006/main"
        | "http://purl.oclc.org/ooxml/drawingml/main" => Ns::A,
        "http://schemas.openxmlformats.org/presentationml/2006/main"
        | "http://purl.oclc.org/ooxml/presentationml/main" => Ns::P,
        "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
        | "http://purl.oclc.org/ooxml/spreadsheetml/main" => Ns::X,
        "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
        | "http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing" => Ns::Wp,
        "http://schemas.openxmlformats.org/drawingml/2006/picture"
        | "http://purl.oclc.org/ooxml/drawingml/picture" => Ns::Pic,
        "http://schemas.openxmlformats.org/drawingml/2006/chart"
        | "http://purl.oclc.org/ooxml/drawingml/chart" => Ns::C,
        "http://schemas.microsoft.com/office/drawing/2014/chartex" => Ns::Cx,
        "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"
        | "http://purl.oclc.org/ooxml/drawingml/spreadsheetDrawing" => Ns::Xdr,
        "http://schemas.openxmlformats.org/drawingml/2006/diagram"
        | "http://purl.oclc.org/ooxml/drawingml/diagram" => Ns::Dgm,
        "http://schemas.microsoft.com/office/drawing/2008/diagram" => Ns::Dsp,
        "http://schemas.openxmlformats.org/officeDocument/2006/math"
        | "http://purl.oclc.org/ooxml/officeDocument/math" => Ns::M,
        "http://schemas.openxmlformats.org/markup-compatibility/2006" => Ns::Mc,
        "http://schemas.microsoft.com/office/word/2010/wordprocessingShape" => Ns::Wps,
        "http://schemas.microsoft.com/office/word/2010/wordprocessingGroup" => Ns::Wpg,
        "http://schemas.microsoft.com/office/word/2010/wordprocessingCanvas" => Ns::Wpc,
        "http://schemas.microsoft.com/office/word/2010/wordml" => Ns::W14,
        "urn:schemas-microsoft-com:vml" => Ns::V,
        "urn:schemas-microsoft-com:office:office" => Ns::O,
        "urn:schemas-microsoft-com:office:word" => Ns::W10,
        "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" => Ns::X14,
        "http://schemas.microsoft.com/office/drawing/2010/main" => Ns::A14,
        "http://schemas.openxmlformats.org/package/2006/relationships" => Ns::Rel,
        "http://schemas.openxmlformats.org/package/2006/content-types" => Ns::Ct,
        "urn:oasis:names:tc:opendocument:xmlns:office:1.0" => Ns::Office,
        "urn:oasis:names:tc:opendocument:xmlns:style:1.0" => Ns::Style,
        "urn:oasis:names:tc:opendocument:xmlns:text:1.0" => Ns::Text,
        "urn:oasis:names:tc:opendocument:xmlns:table:1.0" => Ns::Table,
        "urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" => Ns::Draw,
        "urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" => Ns::Fo,
        "urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" => Ns::Svg,
        "urn:oasis:names:tc:opendocument:xmlns:presentation:1.0" => Ns::Presentation,
        "http://www.w3.org/1999/xlink" => Ns::Xlink,
        "urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0" => Ns::Number,
        "urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" => Ns::Manifest,
        "http://purl.org/dc/elements/1.1/" => Ns::Dc,
        "http://schemas.openxmlformats.org/package/2006/metadata/core-properties" => Ns::Cp,
        _ => Ns::Other,
    }
}

/// Replaces the five predefined entities and character references in `raw`. Attribute
/// values (`attribute`) also turn literal tabs and line breaks into spaces, as XML
/// attribute-value normalization does; text turns `\r\n` and `\r` into `\n`.
fn unescape(raw: &str, attribute: bool) -> Result<String, XmlError> {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &bytes[index..];
        let Some(at) = memchr2(b'&', b'\r', rest)
            .into_iter()
            .chain(if attribute {
                memchr2(b'\n', b'\t', rest)
            } else {
                None
            })
            .min()
        else {
            out.push_str(&raw[index..]);
            break;
        };
        out.push_str(&raw[index..index + at]);
        index += at;
        match bytes[index] {
            b'&' => {
                let Some(end) = memchr(b';', &bytes[index..]) else {
                    return error("an entity reference has no closing ';'");
                };
                let name = &raw[index + 1..index + end];
                index += end + 1;
                match name {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" => out.push('\''),
                    _ => {
                        let code = if let Some(hex) =
                            name.strip_prefix("#x").or_else(|| name.strip_prefix("#X"))
                        {
                            u32::from_str_radix(hex, 16).ok()
                        } else if let Some(decimal) = name.strip_prefix('#') {
                            decimal.parse().ok()
                        } else {
                            return error(format!("undefined entity &{name};"));
                        };
                        match code.and_then(char::from_u32) {
                            Some(ch) => out.push(ch),
                            None => return error(format!("invalid character reference &{name};")),
                        }
                    }
                }
            }
            b'\r' => {
                index += 1;
                if bytes.get(index) == Some(&b'\n') {
                    index += 1;
                }
                out.push(if attribute { ' ' } else { '\n' });
            }
            _ => {
                index += 1;
                out.push(' ');
            }
        }
    }
    Ok(out)
}

fn needs_unescape(raw: &str, attribute: bool) -> bool {
    let bytes = raw.as_bytes();
    memchr2(b'&', b'\r', bytes).is_some() || (attribute && memchr2(b'\n', b'\t', bytes).is_some())
}

/// Escapes `text` for element content.
pub fn escape_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n') => {}
            '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
}

/// Escapes `text` for a double-quoted attribute value.
pub fn escape_attr(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            c if (c as u32) < 0x20 => {}
            '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
}

/// One token of a part, borrowed from its text.
#[derive(Debug)]
pub enum Token<'a> {
    Start(Tag<'a>),
    End(&'a str),
    Text(&'a str),
    CData(&'a str),
    Comment(&'a str),
    Pi(&'a str),
    Eof,
}

/// A start or empty-element tag: its qualified name and its raw attributes.
#[derive(Debug, Clone, Copy)]
pub struct Tag<'a> {
    pub name: &'a str,
    raw: &'a str,
    pub empty: bool,
}

impl<'a> Tag<'a> {
    /// The local part of the name.
    pub fn local(&self) -> &'a str {
        local_name(self.name)
    }

    /// The attributes as (qualified name, raw value).
    pub fn attrs(&self) -> RawAttrs<'a> {
        RawAttrs { rest: self.raw }
    }

    /// The value of the attribute whose local name is `local`, whatever its prefix.
    pub fn attr(&self, local: &str) -> Result<Option<Cow<'a, str>>, XmlError> {
        for item in self.attrs() {
            let (name, raw) = item?;
            if local_name(name) == local {
                return value(raw, true).map(Some);
            }
        }
        Ok(None)
    }
}

/// The text of a raw attribute value or text token, with entities replaced.
pub fn value(raw: &str, attribute: bool) -> Result<Cow<'_, str>, XmlError> {
    if needs_unescape(raw, attribute) {
        unescape(raw, attribute).map(Cow::Owned)
    } else {
        Ok(Cow::Borrowed(raw))
    }
}

pub fn local_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn prefix(name: &str) -> &str {
    name.split_once(':').map_or("", |(prefix, _)| prefix)
}

/// Iterates `name="value"` pairs of a tag.
pub struct RawAttrs<'a> {
    rest: &'a str,
}

impl<'a> Iterator for RawAttrs<'a> {
    type Item = Result<(&'a str, &'a str), XmlError>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.rest.trim_start_matches(is_space);
        if rest.is_empty() {
            self.rest = rest;
            return None;
        }
        let Some(eq) = rest.find('=') else {
            self.rest = "";
            return Some(error("an attribute has no value"));
        };
        let name = rest[..eq].trim_end_matches(is_space);
        let after = rest[eq + 1..].trim_start_matches(is_space);
        let Some(quote) = after.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            self.rest = "";
            return Some(error(format!("attribute {name} has an unquoted value")));
        };
        let body = &after[1..];
        let Some(end) = body.find(quote) else {
            self.rest = "";
            return Some(error(format!("attribute {name} has no closing quote")));
        };
        if name.is_empty() || name.contains(is_space) {
            self.rest = "";
            return Some(error("an attribute has no name"));
        }
        self.rest = &body[end + 1..];
        Some(Ok((name, &body[..end])))
    }
}

fn is_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

/// A pull tokenizer over one part.
pub struct Reader<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> Reader<'a> {
    pub fn new(src: &'a str) -> Self {
        Self {
            src: src.strip_prefix('\u{feff}').unwrap_or(src),
            pos: 0,
            depth: 0,
        }
    }

    pub fn src(&self) -> &'a str {
        self.src
    }

    /// Byte offset of the next token in [`Reader::src`].
    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn next_token(&mut self) -> Result<Token<'a>, XmlError> {
        let bytes = self.src.as_bytes();
        if self.pos >= bytes.len() {
            if self.depth > 0 {
                return error("the part ends inside an element");
            }
            return Ok(Token::Eof);
        }
        if bytes[self.pos] != b'<' {
            let end = memchr(b'<', &bytes[self.pos..]).map_or(bytes.len(), |at| self.pos + at);
            let text = &self.src[self.pos..end];
            self.pos = end;
            return Ok(Token::Text(text));
        }
        let rest = &self.src[self.pos..];
        if let Some(body) = rest.strip_prefix("<!--") {
            let Some(end) = body.find("-->") else {
                return error("a comment is not closed");
            };
            self.pos += 4 + end + 3;
            return Ok(Token::Comment(&body[..end]));
        }
        if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let Some(end) = body.find("]]>") else {
                return error("a CDATA section is not closed");
            };
            self.pos += 9 + end + 3;
            return Ok(Token::CData(&body[..end]));
        }
        if rest.starts_with("<!") {
            if rest.len() >= 9 && rest[2..9].eq_ignore_ascii_case("DOCTYPE") {
                return error("the part declares a DTD, which Office documents never use");
            }
            return error("unexpected markup declaration");
        }
        if let Some(body) = rest.strip_prefix("<?") {
            let Some(end) = body.find("?>") else {
                return error("a processing instruction is not closed");
            };
            self.pos += 2 + end + 2;
            return Ok(Token::Pi(&body[..end]));
        }
        if let Some(body) = rest.strip_prefix("</") {
            let Some(end) = memchr(b'>', body.as_bytes()) else {
                return error("an end tag is not closed");
            };
            let name = body[..end].trim_end_matches(is_space);
            self.pos += 2 + end + 1;
            self.depth = match self.depth.checked_sub(1) {
                Some(depth) => depth,
                None => return error(format!("unexpected end tag </{name}>")),
            };
            return Ok(Token::End(name));
        }
        // A start tag: the name, then attributes up to `>` outside quotes.
        let body = &rest[1..];
        let tag_bytes = body.as_bytes();
        let name_end = tag_bytes
            .iter()
            .position(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/'))
            .unwrap_or(tag_bytes.len());
        let name = &body[..name_end];
        if name.is_empty() {
            return error("a tag has no name");
        }
        let mut index = name_end;
        let mut quote = 0u8;
        loop {
            let Some(&byte) = tag_bytes.get(index) else {
                return error(format!("tag <{name}> is not closed"));
            };
            if quote != 0 {
                if byte == quote {
                    quote = 0;
                }
            } else if byte == b'"' || byte == b'\'' {
                quote = byte;
            } else if byte == b'>' {
                break;
            } else if byte == b'<' {
                return error(format!("tag <{name}> contains '<'"));
            }
            index += 1;
        }
        let empty = index > name_end && tag_bytes[index - 1] == b'/';
        let raw_end = if empty { index - 1 } else { index };
        let raw = &body[name_end.min(raw_end)..raw_end];
        self.pos += 1 + index + 1;
        if !empty {
            self.depth += 1;
        }
        Ok(Token::Start(Tag { name, raw, empty }))
    }

    /// Skips the rest of the element whose start tag was just read.
    pub fn skip_element(&mut self) -> Result<(), XmlError> {
        let target = self.depth - 1;
        while self.depth > target {
            if let Token::Eof = self.next_token()? {
                return error("the part ends inside an element");
            }
        }
        Ok(())
    }
}

/// A node in a [`Xml`] tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(u32);

const NIL: u32 = u32::MAX;

/// A string kept as a range of the part's text, unescaped when read, or owned once edited.
#[derive(Clone, Debug)]
enum Str {
    Src { start: u32, len: u32, escaped: bool },
    Own(Box<str>),
}

#[derive(Clone, Debug)]
struct Attr {
    name: Str,
    ns: Ns,
    value: Str,
}

#[derive(Clone, Debug)]
enum Kind {
    Document,
    Element {
        name: Str,
        ns: Ns,
        attrs: Vec<Attr>,
        empty: bool,
    },
    Text(Str),
    CData(Str),
    Comment(Str),
    Pi(Str),
}

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    parent: u32,
    first: u32,
    last: u32,
    next: u32,
    prev: u32,
}

/// A part's XML as a tree.
#[derive(Clone, Debug)]
pub struct Xml {
    src: String,
    nodes: Vec<Node>,
}

/// Prefix bindings in scope: (prefix, namespace).
struct Scope {
    bindings: Vec<(String, Ns)>,
}

impl Scope {
    fn resolve(&self, prefix: &str) -> Ns {
        if prefix == "xml" {
            return Ns::Xml;
        }
        self.bindings
            .iter()
            .rev()
            .find(|(bound, _)| bound == prefix)
            .map_or(
                if prefix.is_empty() {
                    Ns::None
                } else {
                    Ns::Other
                },
                |(_, ns)| *ns,
            )
    }
}

impl Xml {
    /// Parses a part. A UTF-8 byte order mark is skipped; UTF-16 parts are decoded.
    pub fn parse(bytes: Vec<u8>) -> Result<Xml, XmlError> {
        let src = decode(bytes)?;
        Self::parse_str(src)
    }

    pub fn parse_str(mut src: String) -> Result<Xml, XmlError> {
        if src.starts_with('\u{feff}') {
            src.drain(..3);
        }
        let mut nodes = Vec::with_capacity(src.len() / 24 + 4);
        nodes.push(Node {
            kind: Kind::Document,
            parent: NIL,
            first: NIL,
            last: NIL,
            next: NIL,
            prev: NIL,
        });
        let mut xml = Xml {
            src: String::new(),
            nodes,
        };
        let mut scope = Scope {
            bindings: Vec::new(),
        };
        // Open elements: (node, bindings before it, its name's span).
        let mut open: Vec<(u32, usize, (u32, u32))> = Vec::new();
        let base = src.as_ptr() as usize;
        let span = |text: &str| -> (u32, u32) {
            ((text.as_ptr() as usize - base) as u32, text.len() as u32)
        };
        if src.len() > u32::MAX as usize {
            return error("the part is larger than 4 GiB");
        }
        {
            let mut reader = Reader::new(&src);
            let mut root_seen = false;
            loop {
                let token = reader.next_token()?;
                let parent = open.last().map_or(0, |entry| entry.0);
                match token {
                    Token::Eof => break,
                    Token::Text(text) => {
                        if open.is_empty() {
                            if text.trim_matches(is_space).is_empty() {
                                continue;
                            }
                            return error("text outside the root element");
                        }
                        let (start, len) = span(text);
                        let escaped = needs_unescape(text, false);
                        if escaped {
                            unescape(text, false)?;
                        }
                        xml.append(
                            parent,
                            Kind::Text(Str::Src {
                                start,
                                len,
                                escaped,
                            }),
                        );
                    }
                    Token::CData(text) => {
                        let (start, len) = span(text);
                        xml.append(
                            parent,
                            Kind::CData(Str::Src {
                                start,
                                len,
                                escaped: false,
                            }),
                        );
                    }
                    Token::Comment(text) => {
                        let (start, len) = span(text);
                        xml.append(
                            parent,
                            Kind::Comment(Str::Src {
                                start,
                                len,
                                escaped: false,
                            }),
                        );
                    }
                    Token::Pi(text) => {
                        let (start, len) = span(text);
                        xml.append(
                            parent,
                            Kind::Pi(Str::Src {
                                start,
                                len,
                                escaped: false,
                            }),
                        );
                    }
                    Token::End(name) => {
                        let Some((_, mark, (start, len))) = open.pop() else {
                            return error(format!("unexpected end tag </{name}>"));
                        };
                        if &src[start as usize..(start + len) as usize] != name {
                            return error(format!(
                                "end tag </{name}> does not match its start tag"
                            ));
                        }
                        scope.bindings.truncate(mark);
                    }
                    Token::Start(tag) => {
                        if open.is_empty() {
                            if root_seen {
                                return error("more than one root element");
                            }
                            root_seen = true;
                        }
                        let mark = scope.bindings.len();
                        let mut attrs = Vec::new();
                        for item in tag.attrs() {
                            let (name, raw) = item?;
                            if name == "xmlns" {
                                scope
                                    .bindings
                                    .push((String::new(), namespace(&value(raw, true)?)));
                            } else if let Some(bound) = name.strip_prefix("xmlns:") {
                                scope
                                    .bindings
                                    .push((bound.to_owned(), namespace(&value(raw, true)?)));
                            }
                            let escaped = needs_unescape(raw, true);
                            if escaped {
                                unescape(raw, true)?;
                            }
                            let (nstart, nlen) = span(name);
                            let (vstart, vlen) = span(raw);
                            attrs.push(Attr {
                                name: Str::Src {
                                    start: nstart,
                                    len: nlen,
                                    escaped: false,
                                },
                                ns: Ns::None,
                                value: Str::Src {
                                    start: vstart,
                                    len: vlen,
                                    escaped,
                                },
                            });
                        }
                        for attr in &mut attrs {
                            let Str::Src { start, len, .. } = attr.name else {
                                continue;
                            };
                            let name = &src[start as usize..(start + len) as usize];
                            let p = prefix(name);
                            attr.ns = if p.is_empty() || p == "xmlns" {
                                Ns::None
                            } else {
                                scope.resolve(p)
                            };
                        }
                        let ns = scope.resolve(prefix(tag.name));
                        let (start, len) = span(tag.name);
                        let id = xml.append(
                            parent,
                            Kind::Element {
                                name: Str::Src {
                                    start,
                                    len,
                                    escaped: false,
                                },
                                ns,
                                attrs,
                                empty: tag.empty,
                            },
                        );
                        if tag.empty {
                            scope.bindings.truncate(mark);
                        } else {
                            open.push((id, mark, (start, len)));
                        }
                    }
                }
            }
            if !root_seen {
                return error("the part has no root element");
            }
        }
        if !open.is_empty() {
            return error("the part ends inside an element");
        }
        xml.src = src;
        Ok(xml)
    }

    fn append(&mut self, parent: u32, kind: Kind) -> u32 {
        let id = self.nodes.len() as u32;
        let prev = self.nodes[parent as usize].last;
        self.nodes.push(Node {
            kind,
            parent,
            first: NIL,
            last: NIL,
            next: NIL,
            prev,
        });
        if prev == NIL {
            self.nodes[parent as usize].first = id;
        } else {
            self.nodes[prev as usize].next = id;
        }
        self.nodes[parent as usize].last = id;
        id
    }

    fn str<'s>(&'s self, value: &'s Str) -> &'s str {
        match value {
            Str::Src { start, len, .. } => &self.src[*start as usize..(*start + *len) as usize],
            Str::Own(text) => text,
        }
    }

    fn text_of<'s>(&'s self, value: &'s Str, attribute: bool) -> Cow<'s, str> {
        match value {
            Str::Src { escaped: false, .. } | Str::Own(_) => Cow::Borrowed(self.str(value)),
            Str::Src { .. } => Cow::Owned(unescape(self.str(value), attribute).unwrap_or_default()),
        }
    }

    /// The root element.
    pub fn root(&self) -> NodeId {
        let mut child = self.nodes[0].first;
        while child != NIL {
            if matches!(self.nodes[child as usize].kind, Kind::Element { .. }) {
                return NodeId(child);
            }
            child = self.nodes[child as usize].next;
        }
        NodeId(0)
    }

    /// The element's qualified name as written, or `""` for other nodes.
    pub fn name(&self, node: NodeId) -> &str {
        match &self.nodes[node.0 as usize].kind {
            Kind::Element { name, .. } => self.str(name),
            _ => "",
        }
    }

    pub fn local(&self, node: NodeId) -> &str {
        local_name(self.name(node))
    }

    pub fn ns(&self, node: NodeId) -> Ns {
        match &self.nodes[node.0 as usize].kind {
            Kind::Element { ns, .. } => *ns,
            _ => Ns::None,
        }
    }

    /// Whether `node` is the element `local` in `ns`.
    pub fn is(&self, node: NodeId, ns: Ns, local: &str) -> bool {
        matches!(&self.nodes[node.0 as usize].kind, Kind::Element { ns: n, .. } if *n == ns)
            && self.local(node) == local
    }

    pub fn is_element(&self, node: NodeId) -> bool {
        matches!(self.nodes[node.0 as usize].kind, Kind::Element { .. })
    }

    pub fn parent(&self, node: NodeId) -> Option<NodeId> {
        let parent = self.nodes[node.0 as usize].parent;
        (parent != NIL && parent != 0).then_some(NodeId(parent))
    }

    /// Child nodes of every kind.
    pub fn nodes(&self, node: NodeId) -> Children<'_> {
        Children {
            xml: self,
            next: self.nodes[node.0 as usize].first,
            elements: false,
        }
    }

    /// Child elements.
    pub fn children(&self, node: NodeId) -> Children<'_> {
        Children {
            xml: self,
            next: self.nodes[node.0 as usize].first,
            elements: true,
        }
    }

    pub fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        let mut next = self.nodes[node.0 as usize].next;
        while next != NIL {
            if self.is_element(NodeId(next)) {
                return Some(NodeId(next));
            }
            next = self.nodes[next as usize].next;
        }
        None
    }

    /// The first child element `local` in `ns`.
    pub fn child(&self, node: NodeId, ns: Ns, local: &str) -> Option<NodeId> {
        self.children(node).find(|&child| self.is(child, ns, local))
    }

    /// Every child element `local` in `ns`.
    pub fn children_named<'s>(
        &'s self,
        node: NodeId,
        ns: Ns,
        local: &'s str,
    ) -> impl Iterator<Item = NodeId> + 's {
        self.children(node)
            .filter(move |&child| self.is(child, ns, local))
    }

    /// The element reached by following `path` of child names in `ns`.
    pub fn path(&self, node: NodeId, ns: Ns, path: &[&str]) -> Option<NodeId> {
        let mut at = node;
        for step in path {
            at = self.child(at, ns, step)?;
        }
        Some(at)
    }

    /// The value of attribute `local` in namespace `ns` (`Ns::None` for an unprefixed one).
    pub fn attr(&self, node: NodeId, ns: Ns, local: &str) -> Option<Cow<'_, str>> {
        let Kind::Element { attrs, .. } = &self.nodes[node.0 as usize].kind else {
            return None;
        };
        attrs
            .iter()
            .find(|attr| attr.ns == ns && local_name(self.str(&attr.name)) == local)
            .map(|attr| self.text_of(&attr.value, true))
    }

    /// The value of the attribute `local` with or without a prefix: OOXML writers put
    /// `w:val` on WordprocessingML elements, but some leave the prefix off.
    pub fn attr_any(&self, node: NodeId, local: &str) -> Option<Cow<'_, str>> {
        let Kind::Element { attrs, .. } = &self.nodes[node.0 as usize].kind else {
            return None;
        };
        attrs
            .iter()
            .find(|attr| {
                local_name(self.str(&attr.name)) == local
                    && !self.str(&attr.name).starts_with("xmlns")
            })
            .map(|attr| self.text_of(&attr.value, true))
    }

    /// Every attribute as (qualified name, namespace, value).
    pub fn attrs(&self, node: NodeId) -> Vec<(&str, Ns, Cow<'_, str>)> {
        let Kind::Element { attrs, .. } = &self.nodes[node.0 as usize].kind else {
            return Vec::new();
        };
        attrs
            .iter()
            .map(|attr| {
                (
                    self.str(&attr.name),
                    attr.ns,
                    self.text_of(&attr.value, true),
                )
            })
            .collect()
    }

    /// The node's own text, for text and CDATA nodes.
    pub fn node_text(&self, node: NodeId) -> Option<Cow<'_, str>> {
        match &self.nodes[node.0 as usize].kind {
            Kind::Text(text) => Some(self.text_of(text, false)),
            Kind::CData(text) => Some(Cow::Borrowed(self.str(text))),
            _ => None,
        }
    }

    /// The concatenated text of the element's direct text children.
    pub fn text(&self, node: NodeId) -> Cow<'_, str> {
        let mut pieces = self.nodes(node).filter_map(|child| self.node_text(child));
        let Some(first) = pieces.next() else {
            return Cow::Borrowed("");
        };
        match pieces.next() {
            None => first,
            Some(second) => {
                let mut text = first.into_owned();
                text.push_str(&second);
                for piece in pieces {
                    text.push_str(&piece);
                }
                Cow::Owned(text)
            }
        }
    }

    /// Every element below `node` in document order, `node` excluded.
    pub fn descendants(&self, node: NodeId) -> Descendants<'_> {
        Descendants {
            xml: self,
            root: node.0,
            next: self.nodes[node.0 as usize].first,
        }
    }

    // Editing.

    fn kind_mut(&mut self, node: NodeId) -> &mut Kind {
        &mut self.nodes[node.0 as usize].kind
    }

    /// Sets attribute `name` (qualified, as it should be written) to `value`.
    pub fn set_attr(&mut self, node: NodeId, name: &str, value: &str) {
        let src = &self.src;
        let ns_of = |name: &str| match prefix(name) {
            "" => Ns::None,
            "w" => Ns::W,
            "r" => Ns::R,
            "a" => Ns::A,
            "xml" => Ns::Xml,
            _ => Ns::Other,
        };
        let Kind::Element { attrs, .. } = &mut self.nodes[node.0 as usize].kind else {
            return;
        };
        let existing = attrs.iter_mut().find(|attr| {
            let text = match &attr.name {
                Str::Src { start, len, .. } => &src[*start as usize..(*start + *len) as usize],
                Str::Own(text) => text,
            };
            text == name
        });
        match existing {
            Some(attr) => attr.value = Str::Own(value.into()),
            None => attrs.push(Attr {
                name: Str::Own(name.into()),
                ns: ns_of(name),
                value: Str::Own(value.into()),
            }),
        }
    }

    pub fn remove_attr(&mut self, node: NodeId, name: &str) {
        let src = &self.src;
        if let Kind::Element { attrs, .. } = &mut self.nodes[node.0 as usize].kind {
            attrs.retain(|attr| {
                let text = match &attr.name {
                    Str::Src { start, len, .. } => &src[*start as usize..(*start + *len) as usize],
                    Str::Own(text) => text,
                };
                text != name
            });
        }
    }

    /// Replaces the children of `node` with one text node.
    pub fn set_text(&mut self, node: NodeId, text: &str) {
        let children: Vec<NodeId> = self.nodes(node).collect();
        for child in children {
            self.detach(child);
        }
        self.append(node.0, Kind::Text(Str::Own(text.into())));
        if let Kind::Element { empty, .. } = self.kind_mut(node) {
            *empty = false;
        }
    }

    /// A new element, not yet in the tree, in the namespace its prefix names.
    pub fn create(&mut self, name: &str, ns: Ns) -> NodeId {
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            kind: Kind::Element {
                name: Str::Own(name.into()),
                ns,
                attrs: Vec::new(),
                empty: true,
            },
            parent: NIL,
            first: NIL,
            last: NIL,
            next: NIL,
            prev: NIL,
        });
        NodeId(id)
    }

    /// A new text node, not yet in the tree.
    pub fn create_text(&mut self, text: &str) -> NodeId {
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            kind: Kind::Text(Str::Own(text.into())),
            parent: NIL,
            first: NIL,
            last: NIL,
            next: NIL,
            prev: NIL,
        });
        NodeId(id)
    }

    /// Removes `node` from its parent; it stays in the arena, unreachable.
    pub fn detach(&mut self, node: NodeId) {
        let Node {
            parent, prev, next, ..
        } = self.nodes[node.0 as usize];
        if parent == NIL {
            return;
        }
        if prev == NIL {
            self.nodes[parent as usize].first = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == NIL {
            self.nodes[parent as usize].last = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
        let entry = &mut self.nodes[node.0 as usize];
        entry.parent = NIL;
        entry.prev = NIL;
        entry.next = NIL;
    }

    /// Appends the detached `child` as the last child of `parent`.
    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        self.detach(child);
        let last = self.nodes[parent.0 as usize].last;
        {
            let entry = &mut self.nodes[child.0 as usize];
            entry.parent = parent.0;
            entry.prev = last;
            entry.next = NIL;
        }
        if last == NIL {
            self.nodes[parent.0 as usize].first = child.0;
        } else {
            self.nodes[last as usize].next = child.0;
        }
        self.nodes[parent.0 as usize].last = child.0;
        if let Kind::Element { empty, .. } = self.kind_mut(parent) {
            *empty = false;
        }
    }

    /// Inserts the detached `node` just before `before`.
    pub fn insert_before(&mut self, before: NodeId, node: NodeId) {
        self.detach(node);
        let Node { parent, prev, .. } = self.nodes[before.0 as usize];
        {
            let entry = &mut self.nodes[node.0 as usize];
            entry.parent = parent;
            entry.prev = prev;
            entry.next = before.0;
        }
        self.nodes[before.0 as usize].prev = node.0;
        if prev == NIL {
            self.nodes[parent as usize].first = node.0;
        } else {
            self.nodes[prev as usize].next = node.0;
        }
    }

    /// Inserts the detached `node` just after `after`.
    pub fn insert_after(&mut self, after: NodeId, node: NodeId) {
        match self.nodes[after.0 as usize].next {
            NIL => {
                let parent = self.nodes[after.0 as usize].parent;
                self.append_child(NodeId(parent), node);
            }
            next => self.insert_before(NodeId(next), node),
        }
    }

    /// A deep copy of `node`, detached, in this tree.
    pub fn deep_copy(&mut self, node: NodeId) -> NodeId {
        let kind = self.nodes[node.0 as usize].kind.clone();
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            kind,
            parent: NIL,
            first: NIL,
            last: NIL,
            next: NIL,
            prev: NIL,
        });
        let children: Vec<NodeId> = self.nodes(node).collect();
        for child in children {
            let copy = self.deep_copy(child);
            self.append_child(NodeId(id), copy);
        }
        NodeId(id)
    }

    /// A deep copy of `node` of another tree, detached, in this tree.
    pub fn import(&mut self, other: &Xml, node: NodeId) -> NodeId {
        let owned = |value: &Str| Str::Own(other.str(value).into());
        let kind = match &other.nodes[node.0 as usize].kind {
            Kind::Document => Kind::Document,
            Kind::Element {
                name,
                ns,
                attrs,
                empty,
            } => Kind::Element {
                name: owned(name),
                ns: *ns,
                attrs: attrs
                    .iter()
                    .map(|attr| Attr {
                        name: owned(&attr.name),
                        ns: attr.ns,
                        value: Str::Own(other.text_of(&attr.value, true).into()),
                    })
                    .collect(),
                empty: *empty,
            },
            Kind::Text(text) => Kind::Text(Str::Own(other.text_of(text, false).into())),
            Kind::CData(text) => Kind::CData(owned(text)),
            Kind::Comment(text) => Kind::Comment(owned(text)),
            Kind::Pi(text) => Kind::Pi(owned(text)),
        };
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            kind,
            parent: NIL,
            first: NIL,
            last: NIL,
            next: NIL,
            prev: NIL,
        });
        let children: Vec<NodeId> = other.nodes(node).collect();
        for child in children {
            let copy = self.import(other, child);
            self.append_child(NodeId(id), copy);
        }
        NodeId(id)
    }

    /// The tree written back as XML.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = String::with_capacity(self.src.len() + 64);
        let mut child = self.nodes[0].first;
        while child != NIL {
            self.write_node(&mut out, child);
            child = self.nodes[child as usize].next;
        }
        out.into_bytes()
    }

    fn write_node(&self, out: &mut String, start: u32) {
        // Iterative, so a deep tree cannot exhaust the stack.
        let mut stack: Vec<(u32, bool)> = vec![(start, false)];
        while let Some((id, closing)) = stack.pop() {
            let node = &self.nodes[id as usize];
            match &node.kind {
                Kind::Document => {}
                Kind::Element {
                    name, attrs, empty, ..
                } => {
                    if closing {
                        out.push_str("</");
                        out.push_str(self.str(name));
                        out.push('>');
                        continue;
                    }
                    out.push('<');
                    out.push_str(self.str(name));
                    for attr in attrs {
                        out.push(' ');
                        out.push_str(self.str(&attr.name));
                        out.push_str("=\"");
                        match &attr.value {
                            Str::Src { start, len, .. } => {
                                let raw = &self.src[*start as usize..(*start + *len) as usize];
                                // A single-quoted value may hold `"`.
                                if raw.contains('"') {
                                    let _ = write!(out, "{}", raw.replace('"', "&quot;"));
                                } else {
                                    out.push_str(raw);
                                }
                            }
                            Str::Own(text) => escape_attr(out, text),
                        }
                        out.push('"');
                    }
                    if node.first == NIL && *empty {
                        out.push_str("/>");
                        continue;
                    }
                    out.push('>');
                    stack.push((id, true));
                    let mut children = Vec::new();
                    let mut child = node.first;
                    while child != NIL {
                        children.push(child);
                        child = self.nodes[child as usize].next;
                    }
                    for child in children.into_iter().rev() {
                        stack.push((child, false));
                    }
                }
                Kind::Text(text) => match text {
                    Str::Src { start, len, .. } => {
                        out.push_str(&self.src[*start as usize..(*start + *len) as usize]);
                    }
                    Str::Own(text) => escape_text(out, text),
                },
                Kind::CData(text) => {
                    out.push_str("<![CDATA[");
                    out.push_str(self.str(text));
                    out.push_str("]]>");
                }
                Kind::Comment(text) => {
                    out.push_str("<!--");
                    out.push_str(self.str(text));
                    out.push_str("-->");
                }
                Kind::Pi(text) => {
                    out.push_str("<?");
                    out.push_str(&utf8_declaration(self.str(text)));
                    out.push_str("?>");
                    if node.parent == 0 {
                        out.push('\n');
                    }
                }
            }
        }
    }
}

/// A processing instruction as written: the XML declaration names UTF-8, the encoding
/// every part is written in whatever it was read from; others as they are.
fn utf8_declaration(text: &str) -> std::borrow::Cow<'_, str> {
    if !(text.starts_with("xml ") || text.starts_with("xml\t")) {
        return std::borrow::Cow::Borrowed(text);
    }
    let Some(at) = text.find("encoding") else {
        return std::borrow::Cow::Borrowed(text);
    };
    let rest = &text[at + "encoding".len()..];
    let Some(eq) = rest.find('=') else {
        return std::borrow::Cow::Borrowed(text);
    };
    let after = rest[eq + 1..].trim_start();
    let Some(quote) = after.chars().next().filter(|q| *q == '"' || *q == '\'') else {
        return std::borrow::Cow::Borrowed(text);
    };
    let Some(close) = after[1..].find(quote) else {
        return std::borrow::Cow::Borrowed(text);
    };
    let value = &after[1..1 + close];
    if value.eq_ignore_ascii_case("UTF-8") {
        return std::borrow::Cow::Borrowed(text);
    }
    let start = text.len() - after.len() + 1;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    out.push_str("UTF-8");
    out.push_str(&text[start + value.len()..]);
    std::borrow::Cow::Owned(out)
}

/// Decodes a part's bytes: UTF-8 (with or without a byte order mark) or UTF-16.
pub fn decode(bytes: Vec<u8>) -> Result<String, XmlError> {
    let utf16 = |bytes: &[u8], little: bool| -> Result<String, XmlError> {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                if little {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        let text = String::from_utf16(&units).map_err(|_| XmlError("invalid UTF-16".into()))?;
        // The declaration names UTF-16, which the parsed text no longer is.
        Ok(text)
    };
    match bytes.as_slice() {
        [0xff, 0xfe, rest @ ..] => utf16(rest, true),
        [0xfe, 0xff, rest @ ..] => utf16(rest, false),
        [b'<', 0, b'?', 0, ..] => utf16(&bytes, true),
        [0, b'<', 0, b'?', ..] => utf16(&bytes, false),
        _ => String::from_utf8(bytes).map_err(|error| {
            XmlError(format!(
                "the part is not UTF-8 (byte {} is invalid)",
                error.utf8_error().valid_up_to()
            ))
        }),
    }
}

pub struct Children<'a> {
    xml: &'a Xml,
    next: u32,
    elements: bool,
}

impl Iterator for Children<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        while self.next != NIL {
            let id = self.next;
            self.next = self.xml.nodes[id as usize].next;
            if !self.elements || self.xml.is_element(NodeId(id)) {
                return Some(NodeId(id));
            }
        }
        None
    }
}

pub struct Descendants<'a> {
    xml: &'a Xml,
    root: u32,
    next: u32,
}

impl Iterator for Descendants<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        while self.next != NIL {
            let id = self.next;
            let node = &self.xml.nodes[id as usize];
            // Depth first: down, else along, else up and along.
            self.next = if node.first != NIL {
                node.first
            } else {
                let mut at = id;
                loop {
                    if at == self.root {
                        break NIL;
                    }
                    let entry = &self.xml.nodes[at as usize];
                    if entry.next != NIL {
                        break entry.next;
                    }
                    at = entry.parent;
                    if at == self.root || at == NIL {
                        break NIL;
                    }
                }
            };
            if self.xml.is_element(NodeId(id)) {
                return Some(NodeId(id));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Xml {
        Xml::parse(text.as_bytes().to_vec()).expect("parses")
    }

    #[test]
    fn an_untouched_tree_serializes_to_its_source() {
        let source = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><!-- note --><w:body><w:p><w:r><w:t xml:space=\"preserve\"> a &amp; b </w:t></w:r></w:p><w:sectPr/></w:body></w:document>";
        assert_eq!(
            String::from_utf8(parse(source).serialize()).unwrap(),
            source
        );
    }

    #[test]
    fn prefixes_resolve_to_namespaces_whatever_they_are_called() {
        let xml = parse(
            "<x:document xmlns:x=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><x:body><x:p x:val=\"1\"/></x:body></x:document>",
        );
        let body = xml.child(xml.root(), Ns::W, "body").expect("body");
        let p = xml.child(body, Ns::W, "p").expect("p");
        assert_eq!(xml.attr(p, Ns::W, "val").as_deref(), Some("1"));
    }

    #[test]
    fn entities_and_character_references_are_replaced() {
        let xml = parse("<a b=\"&lt;&#65;&#x42;&quot;\">x &gt; y</a>");
        assert_eq!(
            xml.attr(xml.root(), Ns::None, "b").as_deref(),
            Some("<AB\"")
        );
        assert_eq!(xml.text(xml.root()), "x > y");
    }

    #[test]
    fn a_dtd_and_undefined_entities_are_refused() {
        let laughs = "<?xml version=\"1.0\"?><!DOCTYPE lolz [<!ENTITY lol \"lol\"><!ENTITY lol2 \"&lol;&lol;\">]><lolz>&lol2;</lolz>";
        assert!(Xml::parse(laughs.as_bytes().to_vec()).is_err());
        assert!(Xml::parse(b"<a>&nope;</a>".to_vec()).is_err());
    }

    #[test]
    fn mismatched_and_unclosed_tags_are_refused() {
        for bad in ["<a><b></a></b>", "<a>", "<a></a><b/>", "<a b=\"1></a>", ""] {
            assert!(Xml::parse(bad.as_bytes().to_vec()).is_err(), "{bad}");
        }
    }

    #[test]
    fn edits_are_escaped_when_written() {
        let mut xml = parse("<a><b/></a>");
        let b = xml.children(xml.root()).next().expect("b");
        xml.set_attr(b, "v", "1 < 2 & \"3\"");
        xml.set_text(b, "x<y");
        assert_eq!(
            String::from_utf8(xml.serialize()).unwrap(),
            "<a><b v=\"1 &lt; 2 &amp; &quot;3&quot;\">x&lt;y</b></a>"
        );
    }
}
