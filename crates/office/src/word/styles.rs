//! `styles.xml`: document defaults and styles, resolved along their `basedOn` chains. A
//! chain that comes back to a style already on it stops there.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::theme::Theme;
use crate::xml::{NodeId, Ns, Xml};

use super::props::{ParaProps, RunProps};
use super::table::{CellProps, TableProps};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Paragraph,
    Character,
    Table,
    Numbering,
}

/// Formatting a table style applies to one region of a table, such as its first row.
#[derive(Clone, Debug, Default)]
pub struct Conditional {
    pub para: ParaProps,
    pub run: RunProps,
    pub table: TableProps,
    pub cell: CellProps,
}

#[derive(Clone, Debug)]
pub struct StyleDef {
    pub kind: Kind,
    pub name: String,
    pub based_on: Option<String>,
    pub para: ParaProps,
    pub run: RunProps,
    pub table: TableProps,
    pub cell: CellProps,
    /// Conditional formatting by region type (`firstRow`, `band1Horz`, ...).
    pub conditions: Vec<(String, Conditional)>,
}

/// A table style resolved along its chain.
#[derive(Clone, Debug, Default)]
pub struct TableStyle {
    pub para: ParaProps,
    pub run: RunProps,
    pub table: TableProps,
    pub cell: CellProps,
    pub conditions: Vec<(String, Conditional)>,
}

pub struct Styles {
    pub run_defaults: RunProps,
    pub para_defaults: ParaProps,
    styles: HashMap<String, StyleDef>,
    default_paragraph: Option<String>,
    default_character: Option<String>,
    default_table: Option<String>,
    resolved_para: RefCell<HashMap<String, (ParaProps, RunProps)>>,
    resolved_run: RefCell<HashMap<String, RunProps>>,
}

impl Styles {
    /// The defaults Word uses for a document without a styles part.
    pub fn empty() -> Styles {
        Styles {
            run_defaults: RunProps {
                size: Some(20.0),
                fonts: super::props::RunFonts {
                    ascii: Some("Times New Roman".into()),
                    high_ansi: Some("Times New Roman".into()),
                    east_asia: Some("Times New Roman".into()),
                    complex: Some("Times New Roman".into()),
                },
                ..RunProps::default()
            },
            para_defaults: ParaProps::default(),
            styles: HashMap::new(),
            default_paragraph: None,
            default_character: None,
            default_table: None,
            resolved_para: RefCell::default(),
            resolved_run: RefCell::default(),
        }
    }

    pub fn parse(xml: &Xml, theme: &Theme) -> Styles {
        let mut styles = Styles::empty();
        let root = xml.root();
        if let Some(defaults) = xml.child(root, Ns::W, "docDefaults") {
            if let Some(rpr) = xml.path(defaults, Ns::W, &["rPrDefault", "rPr"]) {
                let parsed = RunProps::parse(xml, rpr, theme);
                // Word's own default is 10 pt when the defaults leave the size out.
                styles.run_defaults = RunProps {
                    size: Some(20.0),
                    ..RunProps::default()
                };
                styles.run_defaults.merge(&parsed);
            }
            if let Some(ppr) = xml.path(defaults, Ns::W, &["pPrDefault", "pPr"]) {
                styles.para_defaults = ParaProps::parse(xml, ppr, theme);
            }
        }
        for node in xml.children_named(root, Ns::W, "style") {
            let Some(id) = xml.attr_any(node, "styleId").map(|v| v.into_owned()) else {
                continue;
            };
            let kind = match xml.attr_any(node, "type").as_deref() {
                Some("character") => Kind::Character,
                Some("table") => Kind::Table,
                Some("numbering") => Kind::Numbering,
                _ => Kind::Paragraph,
            };
            let default = xml
                .attr_any(node, "default")
                .is_some_and(|v| matches!(v.as_ref(), "1" | "true" | "on"));
            if default {
                let slot = match kind {
                    Kind::Paragraph => &mut styles.default_paragraph,
                    Kind::Character => &mut styles.default_character,
                    Kind::Table => &mut styles.default_table,
                    Kind::Numbering => continue,
                };
                slot.get_or_insert_with(|| id.clone());
            }
            let def = parse_style(xml, node, kind, theme);
            styles.styles.entry(id).or_insert(def);
        }
        styles
    }

    pub fn get(&self, id: &str) -> Option<&StyleDef> {
        self.styles.get(id)
    }

    pub fn name(&self, id: &str) -> Option<&str> {
        self.styles.get(id).map(|style| style.name.as_str())
    }

    /// Every style: its id, name, kind, the style it is based on, and whether it is the
    /// default of its kind, by id.
    pub fn to_json(&self) -> serde_json::Value {
        let mut ids: Vec<&String> = self.styles.keys().collect();
        ids.sort();
        serde_json::Value::Array(
            ids.into_iter()
                .map(|id| {
                    let style = &self.styles[id];
                    let kind = match style.kind {
                        Kind::Paragraph => "paragraph",
                        Kind::Character => "character",
                        Kind::Table => "table",
                        Kind::Numbering => "numbering",
                    };
                    let default = [
                        &self.default_paragraph,
                        &self.default_character,
                        &self.default_table,
                    ]
                    .iter()
                    .any(|d| d.as_deref() == Some(id.as_str()));
                    serde_json::json!({
                        "id": id,
                        "name": style.name,
                        "type": kind,
                        "based_on": style.based_on,
                        "default": default,
                    })
                })
                .collect(),
        )
    }

    pub fn default_paragraph(&self) -> Option<&str> {
        self.default_paragraph.as_deref()
    }

    pub fn default_table(&self) -> Option<&str> {
        self.default_table.as_deref()
    }

    /// The chain from the root ancestor down to `id`.
    fn chain(&self, id: &str) -> Vec<&StyleDef> {
        let mut chain = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        let mut current = Some(id);
        while let Some(name) = current {
            if seen.contains(&name) {
                break;
            }
            seen.push(name);
            let Some(style) = self.styles.get(name) else {
                break;
            };
            chain.push(style);
            current = style.based_on.as_deref();
        }
        chain.reverse();
        chain
    }

    /// A paragraph style's paragraph and run properties along its chain.
    pub fn paragraph(&self, id: &str) -> (ParaProps, RunProps) {
        if let Some(found) = self.resolved_para.borrow().get(id) {
            return found.clone();
        }
        let mut para = ParaProps::default();
        let mut run = RunProps::default();
        for style in self.chain(id) {
            para.merge(&style.para);
            run.merge(&style.run);
        }
        para.style = Some(id.to_owned());
        self.resolved_para
            .borrow_mut()
            .insert(id.to_owned(), (para.clone(), run.clone()));
        (para, run)
    }

    /// A character style's run properties along its chain.
    pub fn character(&self, id: &str) -> RunProps {
        if let Some(found) = self.resolved_run.borrow().get(id) {
            return found.clone();
        }
        let mut run = RunProps::default();
        for style in self.chain(id) {
            run.merge(&style.run);
        }
        run.style = None;
        self.resolved_run
            .borrow_mut()
            .insert(id.to_owned(), run.clone());
        run
    }

    /// A table style along its chain.
    pub fn table(&self, id: &str) -> TableStyle {
        let mut resolved = TableStyle::default();
        for style in self.chain(id) {
            resolved.para.merge(&style.para);
            resolved.run.merge(&style.run);
            resolved.table.merge(&style.table);
            resolved.cell.merge(&style.cell);
            for (kind, condition) in &style.conditions {
                match resolved
                    .conditions
                    .iter_mut()
                    .find(|(known, _)| known == kind)
                {
                    Some((_, existing)) => {
                        existing.para.merge(&condition.para);
                        existing.run.merge(&condition.run);
                        existing.table.merge(&condition.table);
                        existing.cell.merge(&condition.cell);
                    }
                    None => resolved.conditions.push((kind.clone(), condition.clone())),
                }
            }
        }
        resolved
    }
}

fn parse_style(xml: &Xml, node: NodeId, kind: Kind, theme: &Theme) -> StyleDef {
    let mut def = StyleDef {
        kind,
        name: xml
            .child(node, Ns::W, "name")
            .and_then(|name| xml.attr_any(name, "val"))
            .map(|v| v.into_owned())
            .unwrap_or_default(),
        based_on: xml
            .child(node, Ns::W, "basedOn")
            .and_then(|based| xml.attr_any(based, "val"))
            .map(|v| v.into_owned()),
        para: ParaProps::default(),
        run: RunProps::default(),
        table: TableProps::default(),
        cell: CellProps::default(),
        conditions: Vec::new(),
    };
    for child in xml.children(node) {
        match xml.local(child) {
            "pPr" => def.para = ParaProps::parse(xml, child, theme),
            "rPr" => def.run = RunProps::parse(xml, child, theme),
            "tblPr" => def.table = TableProps::parse(xml, child, theme),
            "tcPr" => def.cell = CellProps::parse(xml, child, theme),
            "trPr" => {}
            "tblStylePr" => {
                let Some(kind) = xml.attr_any(child, "type").map(|v| v.into_owned()) else {
                    continue;
                };
                let mut condition = Conditional::default();
                for part in xml.children(child) {
                    match xml.local(part) {
                        "pPr" => condition.para = ParaProps::parse(xml, part, theme),
                        "rPr" => condition.run = RunProps::parse(xml, part, theme),
                        "tblPr" => condition.table = TableProps::parse(xml, part, theme),
                        "tcPr" => condition.cell = CellProps::parse(xml, part, theme),
                        _ => {}
                    }
                }
                def.conditions.push((kind, condition));
            }
            _ => {}
        }
    }
    def
}
