//! Office documents for pdf-goat, in process: Word, Excel, and PowerPoint files (and
//! OpenDocument and RTF files, read through the same renderers) exported to PDF, read as
//! JSON, edited, and created.

pub mod package;
pub mod xml;

mod chart;
mod drawing;
mod edit;
mod fonts;
mod formula;
mod geometry;
mod numfmt;
mod odf;
mod report;
mod rtf;
mod shapes;
mod sheet;
mod slides;
mod text;
mod theme;
mod word;

use std::path::Path;

use clap::{Arg, ArgMatches, Command};
use goat_common::args::{optional, required};
use goat_common::paths::{Access, Output, new_output, resolve};
use goat_common::{Ctx, GoatError, Registry, Verb};
use pdf_compose::print::{Composer, Info};
use serde_json::{Map, Value};

use crate::package::{Package, fail};
use crate::report::Warnings;
use crate::xml::Ns;

pub fn register(registry: &mut Registry) {
    registry.family_verb(
        "office",
        Verb::new(
            Command::new("export")
                .about("export a Word, Excel, PowerPoint, OpenDocument, or RTF document to PDF")
                .arg(Arg::new("file").required(true))
                .arg(Arg::new("output").short('o').long("output").required(true)),
            office_export,
        ),
    );
    registry.family_verb(
        "office",
        Verb::new(
            Command::new("read")
                .about(
                    "read a Word, Excel, PowerPoint, OpenDocument, or RTF document's content \
                     and structure as JSON",
                )
                .arg(Arg::new("file").required(true))
                .arg(Arg::new("select").long("select").help(
                    "one part: body/N or body/N..M, a header, note, or comment name, \
                     sections, comments, or styles (Word); SHEET or SHEET!A1:D20 (Excel); \
                     slideN or slideN..M (PowerPoint)",
                )),
            office_read,
        ),
    );
    registry.family_verb(
        "office",
        Verb::new(
            Command::new("edit")
                .about(
                    "apply a list of operations to a Word, Excel, or PowerPoint document and \
                     write the result",
                )
                .arg(Arg::new("file").required(true))
                .arg(Arg::new("ops").long("ops").required(true).help(OPS_HELP))
                .arg(Arg::new("output").short('o').long("output").required(true)),
            office_edit,
        ),
    );
    registry.family_verb(
        "office",
        Verb::new(
            Command::new("create")
                .about("create a Word, Excel, or PowerPoint document from a list of operations")
                .arg(
                    Arg::new("kind")
                        .long("kind")
                        .required(true)
                        .value_parser(["docx", "xlsx", "pptx"]),
                )
                .arg(Arg::new("ops").long("ops").help(OPS_HELP))
                .arg(Arg::new("output").short('o').long("output").required(true)),
            office_create,
        ),
    );
    registry.family_verb(
        "convert",
        Verb::new(
            Command::new("from-office")
                .about("convert a Word, Excel, PowerPoint, OpenDocument, or RTF document to PDF")
                .arg(Arg::new("file").required(true))
                .arg(Arg::new("output").short('o').long("output")),
            convert_from_office,
        ),
    );
}

const OPS_HELP: &str = "a JSON list of operations, @FILE to read them from a file, or - for \
                        standard input; each is an object with an \"op\" name and its fields";

fn text(path: &Path) -> Value {
    Value::from(path.to_string_lossy().into_owned())
}

/// The operations text an `--ops` value names.
fn ops_text(value: &str) -> Result<String, GoatError> {
    if value == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).map_err(|error| {
            GoatError::message(format!(
                "cannot read the operations from standard input: {error}"
            ))
        })?;
        return Ok(text);
    }
    match value.strip_prefix('@') {
        Some(path) => {
            let path = resolve(path)?;
            std::fs::read_to_string(&path).map_err(|error| GoatError::os(&error, &path))
        }
        None => Ok(value.to_owned()),
    }
}

fn office_edit(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let source = resolve(required::<String>(matches, "file")?)?;
    let output = new_output(required::<String>(matches, "output")?)?;
    if source == output {
        return fail("output must differ from the input document");
    }
    let ops = edit::parse_ops(&ops_text(required::<String>(matches, "ops")?)?)?;
    let data = std::fs::read(&source).map_err(|error| GoatError::os(&error, &source))?;
    let document = Document::open(data)?;
    if document.format != document.kind.name() {
        let why = if document.format.ends_with('m') {
            ", which holds macros pdf-goat does not keep in step with an edit"
        } else {
            ""
        };
        return fail(format!(
            "office edit changes .docx, .xlsx, and .pptx files; this is an .{} file{why}; \
             office export and office read take it",
            document.format
        ));
    }
    write_edited(
        ctx,
        "office-edit",
        vec![text(&source)],
        &document,
        &ops,
        &output,
    )
}

fn office_create(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let output = new_output(required::<String>(matches, "output")?)?;
    let ops = match optional::<String>(matches, "ops")? {
        Some(value) => edit::parse_ops(&ops_text(value)?)?,
        None => Vec::new(),
    };
    let skeleton = match required::<String>(matches, "kind")?.as_str() {
        "docx" => edit::skeleton::docx(),
        "xlsx" => edit::skeleton::xlsx(),
        _ => edit::skeleton::pptx(),
    };
    let document = Document::open(skeleton)?;
    write_edited(ctx, "office-create", Vec::new(), &document, &ops, &output)
}

fn write_edited(
    ctx: &Ctx,
    verb: &str,
    inputs: Vec<Value>,
    document: &Document,
    ops: &[Map<String, Value>],
    output: &Path,
) -> Result<Map<String, Value>, GoatError> {
    let base = std::env::current_dir().map_err(|error| GoatError::message(error.to_string()))?;
    let (bytes, warnings) = edit::apply(document, ops, &base)?;
    let mut published = Output::new(ctx, output, Access::Default)?;
    published.write_all(&bytes)?;
    published.publish(ctx)?;
    let mut result = Map::new();
    result.insert("verb".into(), verb.into());
    result.insert("inputs".into(), Value::Array(inputs));
    result.insert("outputs".into(), Value::Array(vec![text(output)]));
    result.insert("format".into(), document.kind.name().into());
    result.insert("operations".into(), ops.len().into());
    result.insert("warnings".into(), warnings.to_json());
    Ok(result)
}

fn office_export(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let source = resolve(required::<String>(matches, "file")?)?;
    let output = new_output(required::<String>(matches, "output")?)?;
    export_to(ctx, "office-export", &source, &output)
}

fn office_read(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let source = resolve(required::<String>(matches, "file")?)?;
    let select = optional::<String>(matches, "select")?.map(String::as_str);
    let data = std::fs::read(&source).map_err(|error| GoatError::os(&error, &source))?;
    let document = Document::open(data)?;
    let content = document.read(select)?;
    let mut result = Map::new();
    result.insert("verb".into(), "office-read".into());
    result.insert("inputs".into(), Value::Array(vec![text(&source)]));
    result.insert("format".into(), document.format.into());
    result.insert("document".into(), content);
    if !document.conversion.is_empty() {
        result.insert("warnings".into(), document.conversion.to_json());
    }
    Ok(result)
}

fn convert_from_office(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let source = resolve(required::<String>(matches, "file")?)?;
    let output = match optional::<String>(matches, "output")? {
        Some(output) => new_output(output)?,
        None => new_output(&source.with_extension("pdf").to_string_lossy())?,
    };
    export_to(ctx, "convert-from-office", &source, &output)
}

fn export_to(
    ctx: &Ctx,
    verb: &str,
    source: &Path,
    output: &Path,
) -> Result<Map<String, Value>, GoatError> {
    if source == output {
        return fail("output must differ from the input document");
    }
    let data = std::fs::read(source).map_err(|error| GoatError::os(&error, source))?;
    let document = Document::open(data)?;
    let (bytes, pages, warnings) = document.export()?;
    let mut published = Output::new(ctx, output, Access::Default)?;
    published.write_all(&bytes)?;
    published.publish(ctx)?;
    let mut result = Map::new();
    result.insert("verb".into(), verb.into());
    result.insert("inputs".into(), Value::Array(vec![text(source)]));
    result.insert("outputs".into(), Value::Array(vec![text(output)]));
    result.insert("format".into(), document.format.into());
    result.insert("pages".into(), pages.into());
    result.insert("warnings".into(), warnings.to_json());
    Ok(result)
}

/// The kinds of document this crate reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Word,
    Excel,
    PowerPoint,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Word => "docx",
            Kind::Excel => "xlsx",
            Kind::PowerPoint => "pptx",
        }
    }
}

const OFFICE_DOCUMENT: &str = "officeDocument";

/// An Office document opened from its bytes.
pub struct Document {
    pub package: Package,
    pub kind: Kind,
    /// The main part: `word/document.xml`, `xl/workbook.xml`, or `ppt/presentation.xml`.
    pub main: String,
    /// The file's own format: `docx`, `xlsx`, `pptx`; `docm`, `xlsm`, `pptm` for files
    /// with macros; or `odt`, `ods`, `odp`, `rtf` for files read through their Office
    /// Open XML counterpart.
    pub format: &'static str,
    /// What reading an OpenDocument or RTF file could not carry over.
    pub conversion: Warnings,
}

impl Document {
    /// Opens an Office Open XML package, an OpenDocument package, or an RTF file,
    /// recognising its kind by its content.
    ///
    /// # Errors
    ///
    /// Bytes that are not a readable document of a known kind.
    pub fn open(data: Vec<u8>) -> Result<Document, GoatError> {
        if data.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
            return fail(
                "this is a legacy binary Office file (.doc, .xls, .ppt) or an encrypted one; \
                 pdf-goat reads .docx, .xlsx, .pptx, .odt, .ods, .odp, and .rtf",
            );
        }
        if rtf::detect(&data) {
            let (bytes, conversion) = rtf::convert(&data)?;
            let mut document = Self::from_package(Package::open(bytes)?)?;
            document.format = "rtf";
            document.conversion = conversion;
            return Ok(document);
        }
        let package = Package::open(data)?;
        if let Some(kind) = odf::detect(&package) {
            let (bytes, conversion) = odf::convert(&package, kind)?;
            let mut document = Self::from_package(Package::open(bytes)?)?;
            document.format = kind.name();
            document.conversion = conversion;
            return Ok(document);
        }
        Self::from_package(package)
    }

    fn from_package(package: Package) -> Result<Document, GoatError> {
        let Some(main) = package.main_part(OFFICE_DOCUMENT)? else {
            return fail("the package names no main document part");
        };
        let content = package.content_type(&main).unwrap_or_default();
        // Documents, templates, and shows, with or without macros.
        let kind = if content.contains("wordprocessingml") || content.contains("ms-word.") {
            Kind::Word
        } else if content.contains("spreadsheetml") || content.contains("ms-excel.") {
            Kind::Excel
        } else if content.contains("presentationml") || content.contains("ms-powerpoint.") {
            Kind::PowerPoint
        } else {
            return fail(format!(
                "the main part has content type {content:?}, not a Word, Excel, or PowerPoint document"
            ));
        };
        let format = match (kind, content.contains("macroEnabled")) {
            (Kind::Word, true) => "docm",
            (Kind::Excel, true) => "xlsm",
            (Kind::PowerPoint, true) => "pptm",
            (kind, false) => kind.name(),
        };
        Ok(Document {
            package,
            kind,
            main,
            format,
            conversion: Warnings::default(),
        })
    }

    /// The document drawn as PDF: its bytes, page count, and what was not drawn.
    ///
    /// # Errors
    ///
    /// Parts the drawing needs that are missing or malformed, and layout that needs more
    /// memory or stack than the system has.
    pub fn export(&self) -> Result<(Vec<u8>, usize, Warnings), GoatError> {
        let mut composer = Composer::new();
        let mut warnings = self.conversion.clone();
        warnings.extend(match self.kind {
            Kind::Word => word::render(&self.package, &self.main, &mut composer)?,
            Kind::Excel => sheet::render(&self.package, &self.main, &mut composer)?,
            Kind::PowerPoint => slides::render(&self.package, &self.main, &mut composer)?,
        });
        let pages = composer.page_count();
        let info = self.info();
        let bytes = composer.finish(&info)?;
        Ok((bytes, pages, warnings))
    }

    /// The document's content and structure as JSON, or the part `select` names.
    ///
    /// # Errors
    ///
    /// A selector naming nothing in the document, and parts that cannot be read.
    pub fn read(&self, select: Option<&str>) -> Result<Value, GoatError> {
        match self.kind {
            Kind::Word => word::read::read(&self.package, &self.main, select),
            Kind::Excel => sheet::read::read(&self.package, &self.main, select),
            Kind::PowerPoint => slides::read(&self.package, &self.main, select),
        }
    }

    /// The title, author, subject, and keywords the package's core properties give.
    fn info(&self) -> Info {
        let mut info = Info::default();
        let Some(core) = self
            .package
            .main_part("metadata/core-properties")
            .ok()
            .flatten()
        else {
            return info;
        };
        let Ok(xml) = self.package.xml(&core) else {
            return info;
        };
        let root = xml.root();
        let field = |ns: Ns, name: &str| {
            xml.child(root, ns, name)
                .map(|node| xml.text(node).trim().to_owned())
                .unwrap_or_default()
        };
        info.title = field(Ns::Dc, "title");
        info.author = field(Ns::Dc, "creator");
        info.subject = field(Ns::Dc, "subject");
        info.keywords = field(Ns::Cp, "keywords");
        info
    }
}
