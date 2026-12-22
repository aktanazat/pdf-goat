//! `office edit` and `office create`: a list of operations applied to a document in
//! memory, every one checked, and the package written only when all of them succeed.
//! Parts no operation changes are copied byte for byte.

mod refs;
mod sheet;
pub mod skeleton;
mod slides;
mod word;

use std::collections::{BTreeMap, BTreeSet};

use goat_common::GoatError;
use serde_json::{Map, Value};

use crate::package::{Package, Writer, fail, part_dir};
use crate::report::Warnings;
use crate::xml::{NodeId, Ns, Xml};

pub const RELATIONSHIPS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE_RELATIONSHIPS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

/// The namespaces new content is written in, by their usual prefixes.
pub const NAMESPACES: &[(&str, &str)] = &[
    (
        "w",
        "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
    ),
    ("r", RELATIONSHIPS),
    ("a", "http://schemas.openxmlformats.org/drawingml/2006/main"),
    (
        "p",
        "http://schemas.openxmlformats.org/presentationml/2006/main",
    ),
    (
        "wp",
        "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing",
    ),
    (
        "pic",
        "http://schemas.openxmlformats.org/drawingml/2006/picture",
    ),
    (
        "x",
        "http://schemas.openxmlformats.org/spreadsheetml/2006/main",
    ),
];

/// A document's parts as edits change them.
pub struct Edits<'p> {
    package: &'p Package,
    parts: BTreeMap<String, Xml>,
    changed: BTreeSet<String>,
    binary: BTreeMap<String, Vec<u8>>,
    removed: BTreeSet<String>,
    pub warnings: Warnings,
    /// Cells operations wrote, by sheet name, for recalculation.
    pub changed_cells: BTreeSet<(String, u32, u32)>,
    /// Rows or columns moved or sheets removed: every formula is recalculated.
    pub recalculate_all: bool,
}

impl<'p> Edits<'p> {
    pub fn new(package: &'p Package) -> Self {
        Self {
            package,
            parts: BTreeMap::new(),
            changed: BTreeSet::new(),
            binary: BTreeMap::new(),
            removed: BTreeSet::new(),
            warnings: Warnings::default(),
            changed_cells: BTreeSet::new(),
            recalculate_all: false,
        }
    }

    pub fn exists(&self, name: &str) -> bool {
        !self.removed.contains(name)
            && (self.parts.contains_key(name)
                || self.binary.contains_key(name)
                || self.package.has(name))
    }

    fn load(&mut self, name: &str) -> Result<(), GoatError> {
        if self.removed.contains(name) {
            return fail(format!("part {name} was removed by an earlier operation"));
        }
        if !self.parts.contains_key(name) {
            let xml = self.package.xml(name)?;
            self.parts.insert(name.to_owned(), xml);
        }
        Ok(())
    }

    /// A part to read.
    pub fn read(&mut self, name: &str) -> Result<&Xml, GoatError> {
        self.load(name)?;
        self.parts
            .get(name)
            .ok_or_else(|| GoatError::message(format!("the document has no part {name}")))
    }

    /// A part to change; it is written anew.
    pub fn write(&mut self, name: &str) -> Result<&mut Xml, GoatError> {
        self.load(name)?;
        self.changed.insert(name.to_owned());
        self.parts
            .get_mut(name)
            .ok_or_else(|| GoatError::message(format!("the document has no part {name}")))
    }

    /// Adds a new XML part with its content type.
    pub fn add_xml(&mut self, name: &str, xml: Xml, content_type: &str) -> Result<(), GoatError> {
        self.removed.remove(name);
        self.parts.insert(name.to_owned(), xml);
        self.changed.insert(name.to_owned());
        self.set_override(name, content_type)
    }

    /// Adds a new binary part, registering its extension's content type.
    pub fn add_binary(
        &mut self,
        name: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<(), GoatError> {
        self.removed.remove(name);
        self.binary.insert(name.to_owned(), bytes);
        let extension = name
            .rsplit_once('.')
            .map_or("", |(_, e)| e)
            .to_ascii_lowercase();
        self.ensure_default(&extension, content_type)
    }

    /// Removes a part, its relationships part, and its content type override.
    pub fn remove(&mut self, name: &str) -> Result<(), GoatError> {
        self.parts.remove(name);
        self.binary.remove(name);
        self.changed.remove(name);
        self.removed.insert(name.to_owned());
        let rels = rels_name(name);
        if self.exists(&rels) {
            self.parts.remove(&rels);
            self.changed.remove(&rels);
            self.removed.insert(rels);
        }
        let types = self.write("[Content_Types].xml")?;
        let part = format!("/{name}");
        let overrides: Vec<NodeId> = types
            .children(types.root())
            .filter(|&n| {
                types.local(n) == "Override"
                    && types
                        .attr(n, Ns::None, "PartName")
                        .is_some_and(|p| p.eq_ignore_ascii_case(&part))
            })
            .collect();
        for node in overrides {
            types.detach(node);
        }
        Ok(())
    }

    /// The content type of a part as earlier operations left the package.
    pub fn content_type(&mut self, name: &str) -> Result<Option<String>, GoatError> {
        let types = self.read("[Content_Types].xml")?;
        Ok(crate::package::content_type_in(types, name))
    }

    /// A part name like `pattern` with `{}` replaced by the first number not yet taken.
    pub fn unique_name(&self, pattern: &str) -> String {
        (1..)
            .map(|n| pattern.replace("{}", &n.to_string()))
            .find(|name| !self.exists(name))
            .unwrap_or_else(|| pattern.replace("{}", "1"))
    }

    fn set_override(&mut self, name: &str, content_type: &str) -> Result<(), GoatError> {
        let types = self.write("[Content_Types].xml")?;
        let types_root = types.root();
        let part = format!("/{name}");
        if let Some(existing) = types.children(types_root).find(|&n| {
            types
                .attr(n, Ns::None, "PartName")
                .is_some_and(|p| p.eq_ignore_ascii_case(&part))
        }) {
            types.set_attr(existing, "ContentType", content_type);
            return Ok(());
        }
        let node = types.create("Override", Ns::Ct);
        types.set_attr(node, "PartName", &part);
        types.set_attr(node, "ContentType", content_type);
        types.append_child(types_root, node);
        Ok(())
    }

    fn ensure_default(&mut self, extension: &str, content_type: &str) -> Result<(), GoatError> {
        let types = self.read("[Content_Types].xml")?;
        let root = types.root();
        let known = types.children(root).any(|n| {
            types.local(n) == "Default"
                && types
                    .attr(n, Ns::None, "Extension")
                    .is_some_and(|e| e.eq_ignore_ascii_case(extension))
        });
        if known {
            return Ok(());
        }
        let types = self.write("[Content_Types].xml")?;
        let node = types.create("Default", Ns::Ct);
        types.set_attr(node, "Extension", extension);
        types.set_attr(node, "ContentType", content_type);
        // Defaults come before overrides.
        match types.children(root).find(|&n| types.local(n) == "Override") {
            Some(first) => types.insert_before(first, node),
            None => types.append_child(root, node),
        }
        Ok(())
    }

    /// The relationships part of `part`, created when it has none.
    fn rels_xml(&mut self, part: &str) -> Result<&mut Xml, GoatError> {
        let name = rels_name(part);
        if !self.exists(&name) {
            let xml = Xml::parse_str(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"{PACKAGE_RELATIONSHIPS}\"></Relationships>"
            ))
            .map_err(|error| GoatError::message(error.to_string()))?;
            self.parts.insert(name.clone(), xml);
            self.removed.remove(&name);
        }
        self.write(&name)
    }

    /// Adds a relationship from `part` of type `kind` (the last segment of its URI) to
    /// `target` (a part name, or a URI when `external`); its new id.
    pub fn add_rel(
        &mut self,
        part: &str,
        kind: &str,
        target: &str,
        external: bool,
    ) -> Result<String, GoatError> {
        let relative = if external {
            target.to_owned()
        } else {
            relative_target(part_dir(part), target)
        };
        let xml = self.rels_xml(part)?;
        let root = xml.root();
        let taken: BTreeSet<String> = xml
            .children(root)
            .filter_map(|n| xml.attr(n, Ns::None, "Id").map(|i| i.into_owned()))
            .collect();
        let id = (1..)
            .map(|n| format!("rId{n}"))
            .find(|id| !taken.contains(id))
            .unwrap_or_else(|| "rId1".into());
        let node = xml.create("Relationship", Ns::Rel);
        xml.set_attr(node, "Id", &id);
        let uri = if kind.contains("://") {
            kind.to_owned()
        } else {
            format!("{RELATIONSHIPS}/{kind}")
        };
        xml.set_attr(node, "Type", &uri);
        xml.set_attr(node, "Target", &relative);
        if external {
            xml.set_attr(node, "TargetMode", "External");
        }
        xml.append_child(root, node);
        Ok(id)
    }

    /// Removes relationship `id` of `part`.
    pub fn remove_rel(&mut self, part: &str, id: &str) -> Result<(), GoatError> {
        let xml = self.rels_xml(part)?;
        let root = xml.root();
        if let Some(node) = xml
            .children(root)
            .find(|&n| xml.attr(n, Ns::None, "Id").as_deref() == Some(id))
        {
            xml.detach(node);
        }
        Ok(())
    }

    /// The relationships of `part` as they stand after earlier operations.
    pub fn rels(&mut self, part: &str) -> Result<crate::package::Rels, GoatError> {
        let name = rels_name(part);
        if !self.exists(&name) {
            return Ok(crate::package::Rels::default());
        }
        let xml = self.read(&name)?;
        let dir = part_dir(part);
        let root = xml.root();
        let list = xml
            .children(root)
            .filter(|&n| xml.local(n) == "Relationship")
            .map(|n| {
                let external = xml
                    .attr(n, Ns::None, "TargetMode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("External"));
                let target = xml
                    .attr(n, Ns::None, "Target")
                    .map_or_else(String::new, |t| t.into_owned());
                crate::package::Rel {
                    id: xml
                        .attr(n, Ns::None, "Id")
                        .map_or_else(String::new, |i| i.into_owned()),
                    kind: xml
                        .attr(n, Ns::None, "Type")
                        .map_or_else(String::new, |t| t.into_owned()),
                    target: if external {
                        target
                    } else {
                        crate::package::resolve_target(dir, &target)
                    },
                    external,
                }
            })
            .collect();
        Ok(crate::package::Rels { list })
    }

    /// The bytes of a part, new or original.
    pub fn bytes(&self, name: &str) -> Result<Vec<u8>, GoatError> {
        if let Some(bytes) = self.binary.get(name) {
            return Ok(bytes.clone());
        }
        if let Some(xml) = self.parts.get(name) {
            return Ok(xml.serialize());
        }
        self.package.read(name)
    }

    /// The package: changed parts written anew, the rest copied as stored, new ones last.
    pub fn finish(self) -> Result<Vec<u8>, GoatError> {
        let mut writer = Writer::new();
        let mut written = BTreeSet::new();
        for name in self.package.names().map(str::to_owned).collect::<Vec<_>>() {
            if self.removed.contains(&name) || written.contains(&name) {
                continue;
            }
            if self.changed.contains(&name) {
                if let Some(xml) = self.parts.get(&name) {
                    writer.add(&name, &xml.serialize());
                }
            } else if let Some(bytes) = self.binary.get(&name) {
                writer.add(&name, bytes);
            } else {
                writer.copy(self.package, &name)?;
            }
            written.insert(name);
        }
        for (name, xml) in &self.parts {
            if self.changed.contains(name) && !written.contains(name) {
                writer.add(name, &xml.serialize());
                written.insert(name.clone());
            }
        }
        for (name, bytes) in &self.binary {
            if !written.contains(name) {
                writer.add(name, bytes);
            }
        }
        Ok(writer.finish())
    }
}

/// The relationships part of `part`.
pub fn rels_name(part: &str) -> String {
    let part = part.trim_start_matches('/');
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// `target` written relative to the directory `dir`.
pub fn relative_target(dir: &str, target: &str) -> String {
    let from: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

/// Parses an XML fragment written with the usual prefixes and imports its elements into
/// `xml`, declaring on the root any prefix it uses that the root does not declare.
pub fn fragment(xml: &mut Xml, text: &str) -> Result<Vec<NodeId>, GoatError> {
    let declarations: String = NAMESPACES
        .iter()
        .map(|(prefix, uri)| format!(" xmlns:{prefix}=\"{uri}\""))
        .collect();
    let parsed = Xml::parse_str(format!("<fragment{declarations}>{text}</fragment>"))
        .map_err(|error| GoatError::message(format!("an operation built invalid XML: {error}")))?;
    let holder = parsed.root();
    let root = xml.root();
    for (prefix, uri) in NAMESPACES {
        if !text.contains(&format!("<{prefix}:")) && !text.contains(&format!(" {prefix}:")) {
            continue;
        }
        let declared = xml
            .attrs(root)
            .iter()
            .find(|(name, _, _)| *name == format!("xmlns:{prefix}"))
            .map(|(_, _, value)| value.to_string());
        match declared {
            Some(existing) if existing != *uri => {
                return fail(format!(
                    "the document binds the prefix {prefix} to {existing}, not {uri}; this edit cannot be made"
                ));
            }
            Some(_) => {}
            None => xml.set_attr(root, &format!("xmlns:{prefix}"), uri),
        }
    }
    Ok(parsed
        .children(holder)
        .filter(|&n| parsed.is_element(n))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|n| xml.import(&parsed, n))
        .collect())
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    crate::xml::escape_text(&mut out, text);
    out
}

pub fn escape_attr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    crate::xml::escape_attr(&mut out, text);
    out
}

/// One operation: its object, with typed access to its fields.
pub struct Op<'o> {
    pub index: usize,
    pub name: &'o str,
    fields: &'o Map<String, Value>,
}

impl<'o> Op<'o> {
    fn error(&self, message: impl std::fmt::Display) -> GoatError {
        GoatError::message(format!(
            "operation {} ({}): {message}",
            self.index + 1,
            self.name
        ))
    }

    pub fn fail<T>(&self, message: impl std::fmt::Display) -> Result<T, GoatError> {
        Err(self.error(message))
    }

    pub fn has(&self, key: &str) -> bool {
        self.fields.get(key).is_some_and(|v| !v.is_null())
    }

    pub fn value(&self, key: &str) -> Option<&'o Value> {
        self.fields.get(key).filter(|v| !v.is_null())
    }

    pub fn str(&self, key: &str) -> Result<&'o str, GoatError> {
        match self.value(key) {
            Some(Value::String(s)) => Ok(s),
            Some(_) => self.fail(format!("{key} must be text")),
            None => self.fail(format!("{key} is required")),
        }
    }

    pub fn opt_str(&self, key: &str) -> Result<Option<&'o str>, GoatError> {
        match self.value(key) {
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => self.fail(format!("{key} must be text")),
            None => Ok(None),
        }
    }

    pub fn opt_f64(&self, key: &str) -> Result<Option<f64>, GoatError> {
        match self.value(key) {
            Some(Value::Number(n)) => Ok(n.as_f64()),
            Some(_) => self.fail(format!("{key} must be a number")),
            None => Ok(None),
        }
    }

    pub fn f64(&self, key: &str) -> Result<f64, GoatError> {
        self.opt_f64(key)?
            .map_or_else(|| self.fail(format!("{key} is required")), Ok)
    }

    pub fn opt_usize(&self, key: &str) -> Result<Option<usize>, GoatError> {
        match self.value(key) {
            Some(Value::Number(n)) => match n.as_u64() {
                Some(v) => Ok(Some(v as usize)),
                None => self.fail(format!("{key} must be a whole number of 0 or more")),
            },
            Some(_) => self.fail(format!("{key} must be a number")),
            None => Ok(None),
        }
    }

    pub fn usize(&self, key: &str) -> Result<usize, GoatError> {
        self.opt_usize(key)?
            .map_or_else(|| self.fail(format!("{key} is required")), Ok)
    }

    pub fn opt_bool(&self, key: &str) -> Result<Option<bool>, GoatError> {
        match self.value(key) {
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => self.fail(format!("{key} must be true or false")),
            None => Ok(None),
        }
    }

    /// A text or a list of texts.
    pub fn lines(&self, key: &str) -> Result<Option<Vec<String>>, GoatError> {
        match self.value(key) {
            Some(Value::String(s)) => Ok(Some(s.split('\n').map(str::to_owned).collect())),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item {
                    Value::String(s) => Ok(s.clone()),
                    _ => self.fail(format!("{key} must be text or a list of texts")),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(_) => self.fail(format!("{key} must be text or a list of texts")),
            None => Ok(None),
        }
    }

    /// Rows of values.
    pub fn rows(&self, key: &str) -> Result<Vec<Vec<&'o Value>>, GoatError> {
        let Some(Value::Array(rows)) = self.value(key) else {
            return self.fail(format!(
                "{key} must be a list of rows, each a list of values"
            ));
        };
        rows.iter()
            .map(|row| match row {
                Value::Array(cells) => Ok(cells.iter().collect()),
                _ => self.fail(format!(
                    "{key} must be a list of rows, each a list of values"
                )),
            })
            .collect()
    }

    /// Fails on any field the operation does not know.
    pub fn only(&self, known: &[&str]) -> Result<(), GoatError> {
        for key in self.fields.keys() {
            if key != "op" && !known.contains(&key.as_str()) {
                return self.fail(format!(
                    "unknown field {key:?}; it takes {}",
                    known.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// A colour as RRGGBB.
    pub fn color(&self, key: &str) -> Result<Option<String>, GoatError> {
        let Some(text) = self.opt_str(key)? else {
            return Ok(None);
        };
        let hex = text.trim_start_matches('#');
        if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            Ok(Some(hex.to_ascii_uppercase()))
        } else {
            self.fail(format!("{key} must be a colour as RRGGBB, not {text:?}"))
        }
    }
}

/// Parses the operations text: a JSON list of objects, each with an `op` name.
pub fn parse_ops(text: &str) -> Result<Vec<Map<String, Value>>, GoatError> {
    let value: Value = serde_json::from_str(text).map_err(|error| {
        GoatError::message(format!("the operations are not valid JSON: {error}"))
    })?;
    let list = match value {
        Value::Array(list) => list,
        Value::Object(map) if map.contains_key("ops") => match map.get("ops") {
            Some(Value::Array(list)) => list.clone(),
            _ => return fail("ops must be a list of operations"),
        },
        Value::Object(map) => vec![Value::Object(map)],
        _ => return fail("the operations must be a list of objects, each with an \"op\""),
    };
    list.into_iter()
        .enumerate()
        .map(|(index, item)| match item {
            Value::Object(map) if map.get("op").is_some_and(Value::is_string) => Ok(map),
            _ => fail(format!("operation {} has no \"op\" name", index + 1)),
        })
        .collect()
}

/// Applies `ops` to the document and returns the new package and what was done.
pub fn apply(
    document: &crate::Document,
    ops: &[Map<String, Value>],
    base_dir: &std::path::Path,
) -> Result<(Vec<u8>, Warnings), GoatError> {
    let mut edits = Edits::new(&document.package);
    for (index, fields) in ops.iter().enumerate() {
        let op = Op {
            index,
            name: fields.get("op").and_then(Value::as_str).unwrap_or(""),
            fields,
        };
        match document.kind {
            crate::Kind::Word => word::apply(&mut edits, &document.main, &op, base_dir)?,
            crate::Kind::Excel => sheet::apply(&mut edits, &document.main, &op)?,
            crate::Kind::PowerPoint => slides::apply(&mut edits, &document.main, &op, base_dir)?,
        }
    }
    if document.kind == crate::Kind::Excel {
        sheet::recalculate(&mut edits, &document.main)?;
    }
    drop_signatures(&mut edits)?;
    let warnings = std::mem::take(&mut edits.warnings);
    Ok((edits.finish()?, warnings))
}

/// An edited document no longer matches what its digital signatures signed, so they
/// would show as broken: they are removed, and the warning says so.
fn drop_signatures(edits: &mut Edits<'_>) -> Result<(), GoatError> {
    let origins: Vec<(String, String)> = edits
        .rels("")?
        .all_of("origin")
        .filter(|r| !r.external)
        .map(|r| (r.id.clone(), r.target.clone()))
        .collect();
    if origins.is_empty() {
        return Ok(());
    }
    for (id, origin) in origins {
        let signatures: Vec<String> = edits
            .rels(&origin)?
            .all_of("signature")
            .filter(|r| !r.external)
            .map(|r| r.target.clone())
            .collect();
        for signature in signatures {
            let held: Vec<String> = edits
                .rels(&signature)?
                .list
                .iter()
                .filter(|r| !r.external)
                .map(|r| r.target.clone())
                .collect();
            for part in held {
                if edits.exists(&part) {
                    edits.remove(&part)?;
                }
            }
            if edits.exists(&signature) {
                edits.remove(&signature)?;
            }
        }
        if edits.exists(&origin) {
            edits.remove(&origin)?;
        }
        edits.remove_rel("", &id)?;
    }
    edits.warnings.note(
        "the document's digital signatures were removed: they signed it as it was before this edit",
    );
    Ok(())
}

/// A picture file an operation names.
pub struct Picture {
    pub bytes: Vec<u8>,
    pub extension: &'static str,
    pub content_type: &'static str,
    /// Width and height in pixels.
    pub pixels: (u32, u32),
}

/// A picture file's bytes and content type, from a path relative to `base_dir`.
pub fn picture(op: &Op<'_>, base_dir: &std::path::Path) -> Result<Picture, GoatError> {
    let path = op.str("path")?;
    let full = base_dir.join(goat_common::paths::expanduser(path));
    let bytes = std::fs::read(&full)
        .map_err(|error| op.error(format!("cannot read {}: {error}", full.display())))?;
    let probe = pdf_codec::probe_image_file(&bytes).map_err(|error| {
        op.error(format!(
            "{} is not a picture Office documents hold: {error}",
            full.display()
        ))
    })?;
    let (extension, content_type) = match probe.format {
        pdf_codec::ImageFormat::Png => ("png", "image/png"),
        pdf_codec::ImageFormat::Jpeg => ("jpeg", "image/jpeg"),
        pdf_codec::ImageFormat::Gif => ("gif", "image/gif"),
        pdf_codec::ImageFormat::Bmp => ("bmp", "image/bmp"),
        pdf_codec::ImageFormat::Tiff => ("tiff", "image/tiff"),
        _ => {
            return op.fail(format!(
                "{} is not a PNG, JPEG, GIF, BMP, or TIFF picture",
                full.display()
            ));
        }
    };
    if probe.width == 0 || probe.height == 0 {
        return op.fail(format!("{} has no pixels", full.display()));
    }
    Ok(Picture {
        bytes,
        extension,
        content_type,
        pixels: (probe.width, probe.height),
    })
}
