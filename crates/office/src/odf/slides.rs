//! OpenDocument presentations (`.odp`) read as PowerPoint decks: each page's background,
//! its master page's decorations, frames with text, pictures, and tables, and shapes with
//! their geometry, fill, outline, and text, every property resolved onto the slide.

use goat_common::GoatError;

use crate::edit::escape_attr;
use crate::edit::skeleton::{GROUP, theme};
use crate::package::{Package, Writer};
use crate::report::Warnings;
use crate::xml::{NodeId, Ns, Xml};

use super::draw::{self, emu};
use super::{Props, Styles, color, length, merge};

const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// A slide being written: its shapes, its pictures, and the next shape id.
struct Slide<'a> {
    package: &'a Package,
    styles: &'a Styles,
    shapes: String,
    media: Vec<(String, Vec<u8>)>,
    next_id: u32,
    /// Pictures written so far in the whole deck, for unique names.
    media_base: usize,
}

impl Slide<'_> {
    fn picture(&mut self, href: &str) -> Option<String> {
        let (bytes, extension) = super::picture(self.package, href)?;
        Some(self.add_picture(bytes, extension))
    }

    fn add_picture(&mut self, bytes: Vec<u8>, extension: &str) -> String {
        let name = format!(
            "image{}.{extension}",
            self.media_base + self.media.len() + 1
        );
        self.media.push((name, bytes));
        format!("rIdP{}", self.media.len())
    }

    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }
}

pub fn convert(
    package: &Package,
    content: &Xml,
    styles_xml: Option<&Xml>,
    styles: &Styles,
    warnings: &mut Warnings,
) -> Result<Vec<u8>, GoatError> {
    let presentation = content
        .child(content.root(), Ns::Office, "body")
        .and_then(|b| content.child(b, Ns::Office, "presentation"))
        .ok_or_else(|| GoatError::message("the OpenDocument presentation has no body"))?;
    let pages: Vec<NodeId> = content
        .children_named(presentation, Ns::Draw, "page")
        .collect();
    let first_master = pages
        .first()
        .and_then(|&p| content.attr(p, Ns::Draw, "master-page-name"))
        .map(|m| m.into_owned());
    let layout = styles.layout(first_master.as_deref());
    let (width, height) = (layout.width, layout.height);
    let masters = styles_xml.and_then(|xml| xml.child(xml.root(), Ns::Office, "master-styles"));
    let mut slides = Vec::new();
    let mut media_total = 0;
    for &page in &pages {
        let page_style = content
            .attr(page, Ns::Draw, "style-name")
            .map(|s| styles.resolved("drawing-page", &s))
            .unwrap_or_default();
        let get = |name: &str| {
            page_style
                .page
                .get(&(Ns::Presentation, name.to_owned()))
                .cloned()
        };
        if get("visibility").is_some_and(|v| v == "hidden") {
            warnings.note("hidden slides are not printed");
            continue;
        }
        let master_name = content
            .attr(page, Ns::Draw, "master-page-name")
            .map(|m| m.into_owned());
        let master = masters.and_then(|m| {
            let xml = styles_xml?;
            xml.children(m).find(|&page| {
                master_name
                    .as_deref()
                    .is_some_and(|name| xml.attr(page, Ns::Style, "name").as_deref() == Some(name))
            })
        });
        let mut slide = Slide {
            package,
            styles,
            shapes: String::new(),
            media: Vec::new(),
            next_id: 1,
            media_base: media_total,
        };
        // The background: the page's own fill, else its master page's.
        let mut fill_props = Props::new();
        if let (Some(xml), Some(master)) = (styles_xml, master)
            && let Some(name) = xml.attr(master, Ns::Draw, "style-name")
        {
            merge(
                &mut fill_props,
                &styles.resolved("drawing-page", &name).page,
            );
        }
        if page_style.page.contains_key(&(Ns::Draw, "fill".to_owned())) {
            merge(&mut fill_props, &page_style.page);
        }
        let background = if fill_props
            .get(&(Ns::Draw, "fill".to_owned()))
            .is_some_and(|f| f != "none")
        {
            let fill = draw::fill(styles, &fill_props, &mut |href| slide.picture(href));
            format!("<p:bg><p:bgPr>{fill}<a:effectLst/></p:bgPr></p:bg>")
        } else {
            String::new()
        };
        // The master page's own drawings, then the page's.
        if let (Some(xml), Some(master)) = (styles_xml, master) {
            for node in xml.children(master) {
                let class = xml.attr(node, Ns::Presentation, "class");
                let shown = match class.as_deref() {
                    None => true,
                    Some("page-number") => get("display-page-number").is_some_and(|d| d == "true"),
                    Some("footer") => get("display-footer").is_some_and(|d| d == "true"),
                    Some("date-time") => get("display-date-time").is_some_and(|d| d == "true"),
                    Some(_) => false,
                };
                if shown {
                    shape(&mut slide, xml, node, (0.0, 0.0), warnings)?;
                }
            }
        }
        for node in content.children(page) {
            if xml_is_notes(content, node) {
                continue;
            }
            shape(&mut slide, content, node, (0.0, 0.0), warnings)?;
        }
        media_total += slide.media.len();
        slides.push((background, slide.shapes, slide.media));
    }
    if slides.is_empty() {
        return Err(GoatError::message("the presentation has no slides to show"));
    }
    if pages
        .iter()
        .any(|&p| content.child(p, Ns::Presentation, "notes").is_some())
    {
        warnings.note("speaker notes are not drawn; the slides print without them");
    }
    let mut zip = Writer::new();
    let mut types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/>",
    );
    for extension in super::IMAGE_TYPES {
        types.push_str(&format!(
            "<Default Extension=\"{extension}\" ContentType=\"{}\"/>",
            super::image_type(extension)
        ));
    }
    types.push_str("<Override PartName=\"/ppt/presentation.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml\"/><Override PartName=\"/ppt/slideMasters/slideMaster1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml\"/><Override PartName=\"/ppt/slideLayouts/slideLayout1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml\"/><Override PartName=\"/ppt/theme/theme1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.theme+xml\"/>");
    let mut list = String::new();
    let mut rels = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdM\" Type=\"{R}/slideMaster\" Target=\"slideMasters/slideMaster1.xml\"/><Relationship Id=\"rIdT\" Type=\"{R}/theme\" Target=\"theme/theme1.xml\"/>"
    );
    for (index, (background, shapes, media)) in slides.iter().enumerate() {
        let n = index + 1;
        types.push_str(&format!(
            "<Override PartName=\"/ppt/slides/slide{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slide+xml\"/>"
        ));
        list.push_str(&format!("<p:sldId id=\"{}\" r:id=\"rId{n}\"/>", 255 + n));
        rels.push_str(&format!(
            "<Relationship Id=\"rId{n}\" Type=\"{R}/slide\" Target=\"slides/slide{n}.xml\"/>"
        ));
        zip.add(
            &format!("ppt/slides/slide{n}.xml"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:sld xmlns:a=\"{A}\" xmlns:r=\"{R}\" xmlns:p=\"{P}\"><p:cSld>{background}<p:spTree>{GROUP}{shapes}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>"
            )
            .as_bytes(),
        );
        let mut slide_rels = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdL\" Type=\"{R}/slideLayout\" Target=\"../slideLayouts/slideLayout1.xml\"/>"
        );
        for (index, (name, bytes)) in media.iter().enumerate() {
            slide_rels.push_str(&format!(
                "<Relationship Id=\"rIdP{}\" Type=\"{R}/image\" Target=\"../media/{name}\"/>",
                index + 1
            ));
            zip.add(&format!("ppt/media/{name}"), bytes);
        }
        slide_rels.push_str("</Relationships>");
        zip.add(
            &format!("ppt/slides/_rels/slide{n}.xml.rels"),
            slide_rels.as_bytes(),
        );
    }
    rels.push_str("</Relationships>");
    let core = super::core_properties(package);
    if core.is_some() {
        types.push_str("<Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>");
    }
    types.push_str("</Types>");
    zip.add("[Content_Types].xml", types.as_bytes());
    zip.add(
        "_rels/.rels",
        super::text::package_relationships("ppt/presentation.xml", core.is_some()).as_bytes(),
    );
    if let Some(core) = core {
        zip.add("docProps/core.xml", core.as_bytes());
    }
    zip.add(
        "ppt/presentation.xml",
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:presentation xmlns:a=\"{A}\" xmlns:r=\"{R}\" xmlns:p=\"{P}\"><p:sldMasterIdLst><p:sldMasterId id=\"2147483648\" r:id=\"rIdM\"/></p:sldMasterIdLst><p:sldIdLst>{list}</p:sldIdLst><p:sldSz cx=\"{}\" cy=\"{}\"/><p:notesSz cx=\"6858000\" cy=\"9144000\"/></p:presentation>",
            emu(width),
            emu(height)
        )
        .as_bytes(),
    );
    zip.add("ppt/_rels/presentation.xml.rels", rels.as_bytes());
    zip.add(
        "ppt/slideMasters/slideMaster1.xml",
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:sldMaster xmlns:a=\"{A}\" xmlns:r=\"{R}\" xmlns:p=\"{P}\"><p:cSld><p:bg><p:bgRef idx=\"1001\"><a:schemeClr val=\"bg1\"/></p:bgRef></p:bg><p:spTree>{GROUP}</p:spTree></p:cSld><p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/><p:sldLayoutIdLst><p:sldLayoutId id=\"2147483649\" r:id=\"rIdL\"/></p:sldLayoutIdLst><p:txStyles><p:titleStyle><a:lvl1pPr><a:defRPr sz=\"4400\"/></a:lvl1pPr></p:titleStyle><p:bodyStyle><a:lvl1pPr><a:defRPr sz=\"3200\"/></a:lvl1pPr></p:bodyStyle><p:otherStyle><a:lvl1pPr><a:defRPr sz=\"1800\"/></a:lvl1pPr></p:otherStyle></p:txStyles></p:sldMaster>"
        )
        .as_bytes(),
    );
    zip.add(
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdL\" Type=\"{R}/slideLayout\" Target=\"../slideLayouts/slideLayout1.xml\"/><Relationship Id=\"rIdT\" Type=\"{R}/theme\" Target=\"../theme/theme1.xml\"/></Relationships>").as_bytes(),
    );
    zip.add(
        "ppt/slideLayouts/slideLayout1.xml",
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:sldLayout xmlns:a=\"{A}\" xmlns:r=\"{R}\" xmlns:p=\"{P}\" type=\"blank\" preserve=\"1\"><p:cSld name=\"Blank\"><p:spTree>{GROUP}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sldLayout>").as_bytes(),
    );
    zip.add(
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdM\" Type=\"{R}/slideMaster\" Target=\"../slideMasters/slideMaster1.xml\"/></Relationships>").as_bytes(),
    );
    zip.add("ppt/theme/theme1.xml", theme().as_bytes());
    Ok(zip.finish())
}

fn xml_is_notes(xml: &Xml, node: NodeId) -> bool {
    xml.ns(node) == Ns::Presentation && xml.local(node) == "notes"
}

/// A frame or shape's style: its presentation style over its graphic style.
fn shape_style(styles: &Styles, xml: &Xml, node: NodeId) -> super::Style {
    let mut style = xml
        .attr(node, Ns::Draw, "style-name")
        .map(|name| styles.resolved("graphic", &name))
        .unwrap_or_else(|| styles.resolved("graphic", "standard"));
    if let Some(name) = xml.attr(node, Ns::Presentation, "style-name") {
        let own = styles.resolved("presentation", &name);
        merge(&mut style.graphic, &own.graphic);
        merge(&mut style.text, &own.text);
        merge(&mut style.paragraph, &own.paragraph);
    }
    style
}

/// One drawing object onto the slide, offset by `origin` (points).
fn shape(
    slide: &mut Slide<'_>,
    xml: &Xml,
    node: NodeId,
    origin: (f32, f32),
    warnings: &mut Warnings,
) -> Result<(), GoatError> {
    if xml.ns(node) != Ns::Draw || pdf_host::stack::check().is_err() {
        return Ok(());
    }
    if xml
        .attr(node, Ns::Presentation, "placeholder")
        .is_some_and(|p| p == "true")
    {
        return Ok(());
    }
    let [mut x, mut y, w, h] = draw::frame_box(xml, node);
    let mut rotation = 0.0;
    if let Some((angle, tx, ty)) = draw::transform(xml, node) {
        rotation = angle;
        x += tx;
        y += ty;
    }
    let (x, y) = (x + origin.0, y + origin.1);
    match xml.local(node) {
        "g" => {
            for child in xml.children(node) {
                shape(slide, xml, child, origin, warnings)?;
            }
        }
        "a" => {
            for child in xml.children(node) {
                shape(slide, xml, child, origin, warnings)?;
            }
        }
        "frame" => frame(slide, xml, node, [x, y, w, h], warnings)?,
        "line" | "connector" => {
            let get = |name: &str| {
                xml.attr(node, Ns::Svg, name)
                    .and_then(|v| length(&v))
                    .unwrap_or(0.0)
            };
            let (x1, y1, x2, y2) = (
                get("x1") + origin.0,
                get("y1") + origin.1,
                get("x2") + origin.0,
                get("y2") + origin.1,
            );
            let style = shape_style(slide.styles, xml, node);
            let flip = match (x2 < x1, y2 < y1) {
                (true, true) => " flipH=\"1\" flipV=\"1\"",
                (true, false) => " flipH=\"1\"",
                (false, true) => " flipV=\"1\"",
                (false, false) => "",
            };
            let id = slide.id();
            slide.shapes.push_str(&format!(
                "<p:cxnSp><p:nvCxnSpPr><p:cNvPr id=\"{id}\" name=\"Line {id}\"/><p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr><p:spPr><a:xfrm{flip}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"line\"><a:avLst/></a:prstGeom>{}</p:spPr></p:cxnSp>",
                emu(x1.min(x2)),
                emu(y1.min(y2)),
                emu((x2 - x1).abs()),
                emu((y2 - y1).abs()),
                draw::line(&with_stroke(&style.graphic))
            ));
        }
        "rect" | "ellipse" | "circle" | "custom-shape" | "polygon" | "polyline" | "path"
        | "regular-polygon" => {
            let style = shape_style(slide.styles, xml, node);
            let styles = slide.styles;
            let mut pictures = Vec::new();
            let mut picture = |href: &str| {
                pictures.push(href.to_owned());
                Some(format!("\u{2}{}\u{2}", pictures.len() - 1))
            };
            let props = draw::shape_properties(
                styles,
                xml,
                node,
                &style.graphic,
                draw::Placement {
                    at: [x, y, w, h],
                    rotation,
                },
                warnings,
                &mut picture,
            );
            let props = resolve_pictures(slide, &props, &pictures);
            let body = text_body(slide.styles, xml, node, &style, None);
            let id = slide.id();
            slide.shapes.push_str(&format!(
                "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"Shape {id}\"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr>{props}</p:spPr>{body}</p:sp>"
            ));
        }
        "page-thumbnail" | "caption" | "measure" | "control" | "plugin" | "applet"
        | "floating-frame" | "scene" => {
            warnings.note(&format!("a {} is not drawn", xml.local(node)));
        }
        _ => {}
    }
    Ok(())
}

/// Lines default to a visible stroke where the style gives none.
fn with_stroke(graphic: &Props) -> Props {
    let mut props = graphic.clone();
    props
        .entry((Ns::Draw, "stroke".to_owned()))
        .or_insert_with(|| "solid".into());
    props
}

/// Pictures a fill names are added to the slide after the shape is built: the
/// placeholders the fill left are replaced with relationship ids.
fn resolve_pictures(slide: &mut Slide<'_>, props: &str, pictures: &[String]) -> String {
    let mut out = props.to_owned();
    for (index, href) in pictures.iter().enumerate() {
        let marker = format!("\u{2}{index}\u{2}");
        let rid = slide.picture(href).unwrap_or_default();
        out = out.replace(&marker, &rid);
    }
    out
}

fn frame(
    slide: &mut Slide<'_>,
    xml: &Xml,
    node: NodeId,
    at: [f32; 4],
    warnings: &mut Warnings,
) -> Result<(), GoatError> {
    let [x, y, w, h] = at;
    let style = shape_style(slide.styles, xml, node);
    if let Some(text_box) = xml.child(node, Ns::Draw, "text-box") {
        let class = xml
            .attr(node, Ns::Presentation, "class")
            .map(|c| c.into_owned());
        let outline = match class.as_deref() {
            Some("outline") => xml
                .attr(node, Ns::Presentation, "style-name")
                .and_then(|name| outline_prefix(slide.styles, &name)),
            _ => None,
        };
        let body = text_body(slide.styles, xml, text_box, &style, outline.as_deref());
        let styles = slide.styles;
        let mut pictures = Vec::new();
        let mut picture = |href: &str| {
            pictures.push(href.to_owned());
            Some(format!("\u{2}{}\u{2}", pictures.len() - 1))
        };
        let props = draw::shape_properties(
            styles,
            xml,
            node,
            &style.graphic,
            draw::Placement {
                at: [x, y, w, h],
                rotation: 0.0,
            },
            warnings,
            &mut picture,
        );
        let props = resolve_pictures(slide, &props, &pictures);
        let id = slide.id();
        slide.shapes.push_str(&format!(
            "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{}\"/><p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr><p:spPr>{props}</p:spPr>{body}</p:sp>",
            escape_attr(class.as_deref().unwrap_or("Text"))
        ));
        return Ok(());
    }
    // A table frame also holds a preview picture of the table; the table itself is drawn.
    if let Some(table) = xml.child(node, Ns::Table, "table") {
        let id = slide.id();
        let body = table_xml(slide.styles, xml, table, w);
        slide.shapes.push_str(&format!(
            "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{id}\" name=\"Table {id}\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></p:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\">{body}</a:graphicData></a:graphic></p:graphicFrame>",
            emu(x),
            emu(y),
            emu(w),
            emu(h)
        ));
        return Ok(());
    }
    if xml.child(node, Ns::Draw, "image").is_some() {
        let Some(rid) = super::frame_picture(slide.package, xml, node)
            .map(|(bytes, extension)| slide.add_picture(bytes, extension))
        else {
            if xml.child(node, Ns::Draw, "object").is_some() {
                warnings.note(
                    "charts and embedded objects without a drawable preview picture are not drawn",
                );
            } else {
                warnings.note("a picture the presentation links to or cannot decode is not drawn");
            }
            return Ok(());
        };
        let id = slide.id();
        slide.shapes.push_str(&format!(
            "<p:pic><p:nvPicPr><p:cNvPr id=\"{id}\" name=\"Picture {id}\"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:pic>",
            emu(x),
            emu(y),
            emu(w),
            emu(h)
        ));
        return Ok(());
    }
    if xml.child(node, Ns::Draw, "object").is_some()
        || xml.child(node, Ns::Draw, "object-ole").is_some()
    {
        warnings.note("charts and embedded objects without a preview picture are not drawn");
    }
    Ok(())
}

/// A table as DrawingML: column widths, cell text, fills, and borders.
fn table_xml(styles: &Styles, xml: &Xml, table: NodeId, width: f32) -> String {
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    for child in xml.children(table) {
        match xml.local(child) {
            "table-column" => {
                let repeat = xml
                    .attr(child, Ns::Table, "number-columns-repeated")
                    .and_then(|r| r.parse::<usize>().ok())
                    .unwrap_or(1);
                let column_width = xml
                    .attr(child, Ns::Table, "style-name")
                    .and_then(|s| {
                        styles
                            .resolved("table-column", &s)
                            .column
                            .get(&(Ns::Style, "column-width".to_owned()))
                            .cloned()
                    })
                    .and_then(|w| length(&w));
                columns.extend(std::iter::repeat_n(column_width, repeat));
            }
            "table-row" => rows.push(child),
            "table-header-rows" | "table-rows" => {
                rows.extend(xml.children_named(child, Ns::Table, "table-row"))
            }
            _ => {}
        }
    }
    let count = columns.len().max(1);
    let even = width / count as f32;
    let mut out = String::from("<a:tbl><a:tblPr/><a:tblGrid>");
    for column in &columns {
        out.push_str(&format!(
            "<a:gridCol w=\"{}\"/>",
            emu(column.unwrap_or(even))
        ));
    }
    out.push_str("</a:tblGrid>");
    for row in rows {
        let height = xml
            .attr(row, Ns::Table, "style-name")
            .and_then(|s| {
                styles
                    .resolved("table-row", &s)
                    .row
                    .get(&(Ns::Style, "row-height".to_owned()))
                    .cloned()
            })
            .and_then(|h| length(&h))
            .unwrap_or(20.0);
        out.push_str(&format!("<a:tr h=\"{}\">", emu(height)));
        for cell in xml.children(row) {
            match xml.local(cell) {
                "table-cell" => {
                    let style = xml
                        .attr(cell, Ns::Table, "style-name")
                        .map(|s| styles.resolved("table-cell", &s))
                        .unwrap_or_default();
                    let mut paragraphs = String::new();
                    for p in xml.children(cell).filter(|&c| xml.local(c) == "p") {
                        paragraphs.push_str(&paragraph(styles, xml, p, &style.text, 0, None, None));
                    }
                    if paragraphs.is_empty() {
                        paragraphs.push_str("<a:p><a:endParaRPr lang=\"en-US\"/></a:p>");
                    }
                    let span = xml.attr(cell, Ns::Table, "number-columns-spanned").map(|s| format!(" gridSpan=\"{s}\"")).unwrap_or_default();
                    let fill = style
                        .graphic
                        .get(&(Ns::Draw, "fill-color".to_owned()))
                        .or_else(|| style.cell.get(&(Ns::Fo, "background-color".to_owned())))
                        .and_then(|c| color(c))
                        .map(|hex| format!("<a:solidFill><a:srgbClr val=\"{hex}\"/></a:solidFill>"))
                        .unwrap_or_default();
                    let mut borders = String::new();
                    for (side, element) in [("left", "lnL"), ("right", "lnR"), ("top", "lnT"), ("bottom", "lnB")] {
                        let value = style
                            .cell
                            .get(&(Ns::Fo, format!("border-{side}")))
                            .or_else(|| style.cell.get(&(Ns::Fo, "border".to_owned())));
                        if let Some((w, _, hex)) = value.and_then(|v| super::border(v)) {
                            borders.push_str(&format!(
                                "<a:{element} w=\"{}\"><a:solidFill><a:srgbClr val=\"{hex}\"/></a:solidFill></a:{element}>",
                                emu(w)
                            ));
                        }
                    }
                    out.push_str(&format!(
                        "<a:tc{span}><a:txBody><a:bodyPr/><a:lstStyle/>{paragraphs}</a:txBody><a:tcPr>{borders}{fill}</a:tcPr></a:tc>"
                    ));
                }
                "covered-table-cell" => out.push_str("<a:tc hMerge=\"1\"><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>"),
                _ => {}
            }
        }
        out.push_str("</a:tr>");
    }
    out.push_str("</a:tbl>");
    out
}

/// A text body for the paragraphs and lists under `node`, with the body properties of
/// the shape's style.
fn text_body(
    styles: &Styles,
    xml: &Xml,
    node: NodeId,
    style: &super::Style,
    outline: Option<&str>,
) -> String {
    let mut paragraphs = String::new();
    blocks(styles, xml, node, &style.text, outline, &mut paragraphs);
    if paragraphs.is_empty() {
        return String::new();
    }
    let get = |ns: Ns, name: &str| {
        style
            .graphic
            .get(&(ns, name.to_owned()))
            .map(String::as_str)
    };
    let inset = |name: &str, default: f32| {
        get(Ns::Fo, &format!("padding-{name}"))
            .or(get(Ns::Fo, "padding"))
            .and_then(length)
            .unwrap_or(default)
    };
    let anchor = match get(Ns::Draw, "textarea-vertical-align") {
        Some("middle") => " anchor=\"ctr\"",
        Some("bottom") => " anchor=\"b\"",
        _ => " anchor=\"t\"",
    };
    let wrap = if get(Ns::Fo, "wrap-option") == Some("no-wrap") {
        " wrap=\"none\""
    } else {
        " wrap=\"square\""
    };
    format!(
        "<p:txBody><a:bodyPr lIns=\"{}\" tIns=\"{}\" rIns=\"{}\" bIns=\"{}\"{anchor}{wrap}/><a:lstStyle/>{paragraphs}</p:txBody>",
        emu(inset("left", 7.2)),
        emu(inset("top", 3.6)),
        emu(inset("right", 7.2)),
        emu(inset("bottom", 3.6))
    )
}

/// Paragraphs and lists. List items take their list style's bullet, list headers none;
/// in an outline (body) frame each level takes its outline style, `PREFIX-outlineN`.
fn blocks(
    styles: &Styles,
    xml: &Xml,
    node: NodeId,
    base: &Props,
    outline: Option<&str>,
    out: &mut String,
) {
    for child in xml.children(node) {
        match xml.local(child) {
            "p" | "h" => out.push_str(&paragraph(styles, xml, child, base, 0, None, None)),
            "list" => list(styles, xml, child, base, outline, 0, None, out),
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn list(
    styles: &Styles,
    xml: &Xml,
    node: NodeId,
    base: &Props,
    outline: Option<&str>,
    level: usize,
    inherited: Option<&[super::ListLevel]>,
    out: &mut String,
) {
    let own = xml
        .attr(node, Ns::Text, "style-name")
        .and_then(|s| styles.lists.get(s.as_ref()));
    let levels = own.map(Vec::as_slice).or(inherited);
    let level_style = levels.and_then(|levels| levels.get(level));
    let bullet = level_style.map_or_else(
        || "•".to_owned(),
        |l| {
            l.format
                .as_ref()
                .map_or_else(|| l.bullet.clone(), |_| "•".to_owned())
        },
    );
    let mut text = base.clone();
    if let Some(prefix) = outline
        && level > 0
    {
        merge(
            &mut text,
            &styles
                .resolved("presentation", &format!("{prefix}-outline{}", level + 1))
                .text,
        );
    }
    for item in xml.children(node) {
        let header = xml.local(item) == "list-header";
        for inner in xml.children(item) {
            match xml.local(inner) {
                "p" | "h" => {
                    let shown = if header { "" } else { bullet.as_str() };
                    out.push_str(&paragraph(
                        styles,
                        xml,
                        inner,
                        &text,
                        level,
                        Some(shown),
                        level_style,
                    ));
                }
                "list" => list(styles, xml, inner, base, outline, level + 1, levels, out),
                _ => {}
            }
        }
    }
}

/// The master prefix of a presentation style that is, or comes from, `PREFIX-outline1`.
fn outline_prefix(styles: &Styles, name: &str) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let mut current = Some(name.to_owned());
    while let Some(at) = current {
        if let Some(prefix) = at.strip_suffix("-outline1") {
            return Some(prefix.to_owned());
        }
        if !seen.insert(at.clone()) {
            return None;
        }
        current = styles
            .named
            .get(&("presentation".to_owned(), at))
            .and_then(|s| s.parent.clone());
    }
    None
}

/// One paragraph as DrawingML; a list item's paragraph is indented as its list level says
/// unless its own style sets a margin.
fn paragraph(
    styles: &Styles,
    xml: &Xml,
    node: NodeId,
    base: &Props,
    level: usize,
    bullet: Option<&str>,
    list_level: Option<&super::ListLevel>,
) -> String {
    let mut text = base.clone();
    let mut paragraph_props = Props::new();
    if let Some(name) = xml.attr(node, Ns::Text, "style-name") {
        let style = styles.resolved("paragraph", &name);
        merge(&mut text, &style.text);
        paragraph_props = style.paragraph;
    }
    if let Some(list_level) = list_level
        && !paragraph_props.contains_key(&(Ns::Fo, "margin-left".to_owned()))
    {
        paragraph_props.insert(
            (Ns::Fo, "margin-left".into()),
            format!("{}pt", list_level.indent),
        );
        paragraph_props.insert(
            (Ns::Fo, "text-indent".into()),
            format!("{}pt", -list_level.label),
        );
    }
    let mut runs = String::new();
    let mut space = true;
    draw::runs(styles, xml, node, &text, &mut runs, &mut space);
    format!(
        "<a:p>{}{runs}{}</a:p>",
        draw::paragraph_properties(&paragraph_props, level, bullet),
        draw::text_properties(styles, &text, "endParaRPr")
    )
}
