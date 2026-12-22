//! Office packages: zip archives read part by part with every size checked before memory
//! is spent on it, Open Packaging Convention relationships, and a writer that copies the
//! parts an edit did not touch byte for byte.

use std::collections::HashMap;

use goat_common::GoatError;

use crate::xml::{Ns, Xml};

pub fn fail<T>(message: impl Into<String>) -> Result<T, GoatError> {
    Err(GoatError::message(message))
}

/// One archive member, as the central directory describes it.
#[derive(Clone, Debug)]
struct Entry {
    name: String,
    method: u16,
    flags: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    header: u64,
    time: u16,
    date: u16,
}

/// A zip archive held in memory.
pub struct Package {
    data: Vec<u8>,
    entries: Vec<Entry>,
    by_name: HashMap<String, usize>,
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

const CORRUPT: &str = "the file is not a valid zip archive";

impl Package {
    /// Reads the central directory of `data`.
    pub fn open(data: Vec<u8>) -> Result<Package, GoatError> {
        let corrupt = || GoatError::message(CORRUPT);
        if data.len() < 22 {
            return Err(GoatError::message(
                "the file is too short to be an Office document (a zip archive)",
            ));
        }
        let search_from = data.len().saturating_sub(22 + 65535);
        let eocd = (search_from..=data.len() - 22)
            .rev()
            .find(|&at| data[at..at + 4] == [0x50, 0x4b, 0x05, 0x06])
            .ok_or_else(|| {
                GoatError::message("the file is not an Office document: it is not a zip archive")
            })?;
        let mut count = u64::from(u16_at(&data, eocd + 10).ok_or_else(corrupt)?);
        let mut directory = u64::from(u32_at(&data, eocd + 16).ok_or_else(corrupt)?);
        if eocd >= 20 && data[eocd - 20..eocd - 16] == [0x50, 0x4b, 0x06, 0x07] {
            let record = u64_at(&data, eocd - 12).ok_or_else(corrupt)? as usize;
            if data.get(record..record + 4) != Some(&[0x50, 0x4b, 0x06, 0x06]) {
                return Err(corrupt());
            }
            count = u64_at(&data, record + 32).ok_or_else(corrupt)?;
            directory = u64_at(&data, record + 48).ok_or_else(corrupt)?;
        }
        // Each central directory entry takes at least 46 bytes, so the count cannot pass
        // what the file holds.
        if count > data.len() as u64 / 46 + 1 {
            return Err(corrupt());
        }
        let mut entries = Vec::with_capacity(count as usize);
        let mut at = usize::try_from(directory).map_err(|_| corrupt())?;
        for _ in 0..count {
            if data.get(at..at + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
                return Err(corrupt());
            }
            let flags = u16_at(&data, at + 8).ok_or_else(corrupt)?;
            let method = u16_at(&data, at + 10).ok_or_else(corrupt)?;
            let time = u16_at(&data, at + 12).ok_or_else(corrupt)?;
            let date = u16_at(&data, at + 14).ok_or_else(corrupt)?;
            let crc = u32_at(&data, at + 16).ok_or_else(corrupt)?;
            let mut compressed = u64::from(u32_at(&data, at + 20).ok_or_else(corrupt)?);
            let mut size = u64::from(u32_at(&data, at + 24).ok_or_else(corrupt)?);
            let name_len = usize::from(u16_at(&data, at + 28).ok_or_else(corrupt)?);
            let extra_len = usize::from(u16_at(&data, at + 30).ok_or_else(corrupt)?);
            let comment_len = usize::from(u16_at(&data, at + 32).ok_or_else(corrupt)?);
            let mut header = u64::from(u32_at(&data, at + 42).ok_or_else(corrupt)?);
            let name_bytes = data.get(at + 46..at + 46 + name_len).ok_or_else(corrupt)?;
            let name = String::from_utf8_lossy(name_bytes).into_owned();
            let extra = data
                .get(at + 46 + name_len..at + 46 + name_len + extra_len)
                .ok_or_else(corrupt)?;
            // The zip64 extra field holds, in order, each value its 32-bit field saturates.
            let mut index = 0;
            while index + 4 <= extra.len() {
                let id = u16_at(extra, index).ok_or_else(corrupt)?;
                let len = usize::from(u16_at(extra, index + 2).ok_or_else(corrupt)?);
                if id == 1 {
                    let mut field = index + 4;
                    for value in [&mut size, &mut compressed, &mut header] {
                        if *value == u64::from(u32::MAX) {
                            *value = u64_at(extra, field).ok_or_else(corrupt)?;
                            field += 8;
                        }
                    }
                }
                index += 4 + len;
            }
            entries.push(Entry {
                name,
                method,
                flags,
                crc,
                compressed,
                size,
                header,
                time,
                date,
            });
            at += 46 + name_len + extra_len + comment_len;
        }
        let mut by_name = HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            by_name
                .entry(entry.name.to_ascii_lowercase())
                .or_insert(index);
        }
        Ok(Package {
            data,
            entries,
            by_name,
        })
    }

    /// Member names in archive order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    fn index(&self, name: &str) -> Option<usize> {
        let name = name.trim_start_matches('/');
        self.by_name.get(&name.to_ascii_lowercase()).copied()
    }

    /// Whether the archive holds `name` (part names compare without case, as OPC says).
    pub fn has(&self, name: &str) -> bool {
        self.index(name).is_some()
    }

    /// The archive's own spelling of `name`.
    pub fn canonical(&self, name: &str) -> Option<&str> {
        self.index(name)
            .map(|index| self.entries[index].name.as_str())
    }

    /// The uncompressed size a member declares.
    pub fn size(&self, name: &str) -> Option<u64> {
        self.index(name).map(|index| self.entries[index].size)
    }

    /// The stored bytes of a member, compressed as they are in the archive.
    fn stored(&self, index: usize) -> Result<&[u8], GoatError> {
        let entry = &self.entries[index];
        let corrupt = || GoatError::message(format!("{CORRUPT}: member {} is damaged", entry.name));
        let at = usize::try_from(entry.header).map_err(|_| corrupt())?;
        if self.data.get(at..at + 4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
            return Err(corrupt());
        }
        let name_len = usize::from(u16_at(&self.data, at + 26).ok_or_else(corrupt)?);
        let extra_len = usize::from(u16_at(&self.data, at + 28).ok_or_else(corrupt)?);
        let start = at + 30 + name_len + extra_len;
        let end = usize::try_from(entry.compressed)
            .ok()
            .and_then(|len| start.checked_add(len))
            .ok_or_else(corrupt)?;
        self.data.get(start..end).ok_or_else(corrupt)
    }

    /// The bytes of member `name`. Its declared size must be memory the system can give;
    /// data that inflates past that size, or fails its checksum, is refused.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, GoatError> {
        let index = self
            .index(name)
            .ok_or_else(|| GoatError::message(format!("the document has no part {name}")))?;
        let entry = &self.entries[index];
        if entry.flags & 1 != 0 {
            return fail(format!(
                "part {} is encrypted; open the document in its application and save it without a password",
                entry.name
            ));
        }
        pdf_host::memory::check(entry.size)
            .map_err(|shortfall| GoatError::message(format!("part {} {shortfall}", entry.name)))?;
        let stored = self.stored(index)?;
        let bytes = match entry.method {
            0 => {
                if stored.len() as u64 != entry.size {
                    return fail(format!(
                        "part {} is stored with a size other than it declares",
                        entry.name
                    ));
                }
                stored.to_vec()
            }
            8 => {
                let limit = usize::try_from(entry.size).unwrap_or(usize::MAX);
                let bytes = miniz_oxide::inflate::decompress_to_vec_with_limit(stored, limit)
                    .map_err(|error| {
                        if error.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput {
                            GoatError::message(format!(
                                "part {} inflates past the {} bytes it declares",
                                entry.name, entry.size
                            ))
                        } else {
                            GoatError::message(format!(
                                "part {} is damaged: its compressed data cannot be read",
                                entry.name
                            ))
                        }
                    })?;
                if bytes.len() as u64 != entry.size {
                    return fail(format!(
                        "part {} inflates to {} bytes, not the {} it declares",
                        entry.name,
                        bytes.len(),
                        entry.size
                    ));
                }
                bytes
            }
            method => {
                return fail(format!(
                    "part {} uses zip compression method {method}, which Office does not write",
                    entry.name
                ));
            }
        };
        if crc32fast::hash(&bytes) != entry.crc {
            return fail(format!("part {} fails its checksum", entry.name));
        }
        Ok(bytes)
    }

    /// Member `name` parsed as XML.
    pub fn xml(&self, name: &str) -> Result<Xml, GoatError> {
        let bytes = self.read(name)?;
        Xml::parse(bytes)
            .map_err(|error| GoatError::message(format!("part {name} is not valid XML: {error}")))
    }

    /// The relationships of `part` (the package's own for `""`); none when it has no
    /// relationship part.
    pub fn rels(&self, part: &str) -> Result<Rels, GoatError> {
        let part = part.trim_start_matches('/');
        let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
        let rels_name = if dir.is_empty() {
            format!("_rels/{file}.rels")
        } else {
            format!("{dir}/_rels/{file}.rels")
        };
        if !self.has(&rels_name) {
            return Ok(Rels::default());
        }
        let xml = self.xml(&rels_name)?;
        let mut list = Vec::new();
        for rel in xml.children(xml.root()) {
            if xml.local(rel) != "Relationship" {
                continue;
            }
            let id = xml
                .attr(rel, Ns::None, "Id")
                .unwrap_or_default()
                .into_owned();
            let kind = xml
                .attr(rel, Ns::None, "Type")
                .unwrap_or_default()
                .into_owned();
            let target = xml
                .attr(rel, Ns::None, "Target")
                .unwrap_or_default()
                .into_owned();
            let external = xml
                .attr(rel, Ns::None, "TargetMode")
                .is_some_and(|mode| mode == "External");
            let target = if external {
                target
            } else {
                resolve_target(dir, &target)
            };
            list.push(Rel {
                id,
                kind,
                target,
                external,
            });
        }
        Ok(Rels { list })
    }

    /// The content type `[Content_Types].xml` gives `part`.
    pub fn content_type(&self, part: &str) -> Option<String> {
        content_type_in(&self.xml("[Content_Types].xml").ok()?, part)
    }

    /// The target of the package relationship ending in `kind`.
    pub fn main_part(&self, kind: &str) -> Result<Option<String>, GoatError> {
        Ok(self.rels("")?.by_kind(kind).map(|rel| rel.target.clone()))
    }
}

/// `target` resolved against the directory `dir` of the part that names it.
pub fn resolve_target(dir: &str, target: &str) -> String {
    let target = target.split('#').next().unwrap_or("");
    let joined = if let Some(absolute) = target.strip_prefix('/') {
        absolute.to_owned()
    } else if dir.is_empty() {
        target.to_owned()
    } else {
        format!("{dir}/{target}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for piece in joined.split('/') {
        match piece {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let path = parts.join("/");
    percent_decode(&path)
}

fn percent_decode(text: &str) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The directory of a part name.
pub fn part_dir(part: &str) -> &str {
    part.trim_start_matches('/')
        .rsplit_once('/')
        .map_or("", |(dir, _)| dir)
}

/// One relationship.
#[derive(Clone, Debug)]
pub struct Rel {
    pub id: String,
    /// The relationship type URI.
    pub kind: String,
    /// A part name for internal targets, the URI as written for external ones.
    pub target: String,
    pub external: bool,
}

/// The content type a content-types part `types` gives `part`: its override, else its
/// extension's default.
pub fn content_type_in(types: &Xml, part: &str) -> Option<String> {
    let part = format!("/{}", part.trim_start_matches('/'));
    let extension = part
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let mut default = None;
    for child in types.children(types.root()) {
        match types.local(child) {
            "Override"
                if types
                    .attr(child, Ns::None, "PartName")
                    .is_some_and(|name| name.eq_ignore_ascii_case(&part)) =>
            {
                return types
                    .attr(child, Ns::None, "ContentType")
                    .map(|t| t.into_owned());
            }
            "Default"
                if extension.as_deref().is_some_and(|ext| {
                    types
                        .attr(child, Ns::None, "Extension")
                        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                }) =>
            {
                default = types
                    .attr(child, Ns::None, "ContentType")
                    .map(|t| t.into_owned());
            }
            _ => {}
        }
    }
    default
}

/// A part's relationships.
#[derive(Clone, Debug, Default)]
pub struct Rels {
    pub list: Vec<Rel>,
}

impl Rels {
    pub fn get(&self, id: &str) -> Option<&Rel> {
        self.list.iter().find(|rel| rel.id == id)
    }

    /// The first relationship whose type ends in `/kind`.
    pub fn by_kind(&self, kind: &str) -> Option<&Rel> {
        self.list.iter().find(|rel| rel_kind_is(&rel.kind, kind))
    }

    pub fn all_of<'s>(&'s self, kind: &'s str) -> impl Iterator<Item = &'s Rel> + 's {
        self.list
            .iter()
            .filter(move |rel| rel_kind_is(&rel.kind, kind))
    }
}

pub fn rel_kind_is(uri: &str, kind: &str) -> bool {
    uri.rsplit_once('/').is_some_and(|(_, last)| last == kind)
}

/// A new archive: members copied whole from a package, or written anew.
pub struct Writer {
    out: Vec<u8>,
    central: Vec<u8>,
    count: u64,
}

impl Writer {
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            central: Vec::new(),
            count: 0,
        }
    }

    /// Copies member `name` of `package` as it is stored: the same compressed bytes,
    /// checksum, and time stamp.
    pub fn copy(&mut self, package: &Package, name: &str) -> Result<(), GoatError> {
        let index = package
            .index(name)
            .ok_or_else(|| GoatError::message(format!("the document has no part {name}")))?;
        let entry = &package.entries[index];
        let stored = package.stored(index)?;
        // Bit 3 (sizes after the data) no longer applies: the header carries them.
        let flags = entry.flags & !0x0008;
        self.member(
            &entry.name,
            Member {
                method: entry.method,
                flags,
                crc: entry.crc,
                size: entry.size,
                time: entry.time,
                date: entry.date,
            },
            stored,
        );
        Ok(())
    }

    /// Adds member `name` holding `content`, deflated unless storing is smaller. An ODF
    /// `mimetype` member is always stored.
    pub fn add(&mut self, name: &str, content: &[u8]) {
        let crc = crc32fast::hash(content);
        let deflated =
            (name != "mimetype").then(|| miniz_oxide::deflate::compress_to_vec(content, 6));
        let (method, body): (u16, &[u8]) = match &deflated {
            Some(deflated) if deflated.len() < content.len() => (8, deflated),
            _ => (0, content),
        };
        self.member(
            name,
            Member {
                method,
                flags: 0x0800,
                crc,
                size: content.len() as u64,
                time: 0,
                date: 0x21,
            },
            body,
        );
    }

    fn member(&mut self, name: &str, member: Member, body: &[u8]) {
        let offset = self.out.len() as u64;
        let name_bytes = name.as_bytes();
        let compressed = body.len() as u64;
        let big = member.size >= u64::from(u32::MAX)
            || compressed >= u64::from(u32::MAX)
            || offset >= u64::from(u32::MAX);
        let clamp = |value: u64| -> u32 { if big { u32::MAX } else { value as u32 } };
        let version: u16 = if big { 45 } else { 20 };
        // Local header.
        self.out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        self.out.extend_from_slice(&version.to_le_bytes());
        self.out.extend_from_slice(&member.flags.to_le_bytes());
        self.out.extend_from_slice(&member.method.to_le_bytes());
        self.out.extend_from_slice(&member.time.to_le_bytes());
        self.out.extend_from_slice(&member.date.to_le_bytes());
        self.out.extend_from_slice(&member.crc.to_le_bytes());
        self.out.extend_from_slice(&clamp(compressed).to_le_bytes());
        self.out
            .extend_from_slice(&clamp(member.size).to_le_bytes());
        self.out
            .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        let local_extra: Vec<u8> = if big {
            let mut extra = vec![1, 0, 16, 0];
            extra.extend_from_slice(&member.size.to_le_bytes());
            extra.extend_from_slice(&compressed.to_le_bytes());
            extra
        } else {
            Vec::new()
        };
        self.out
            .extend_from_slice(&(local_extra.len() as u16).to_le_bytes());
        self.out.extend_from_slice(name_bytes);
        self.out.extend_from_slice(&local_extra);
        self.out.extend_from_slice(body);
        // Central directory entry.
        let central_extra: Vec<u8> = if big {
            let mut extra = vec![1, 0, 24, 0];
            extra.extend_from_slice(&member.size.to_le_bytes());
            extra.extend_from_slice(&compressed.to_le_bytes());
            extra.extend_from_slice(&offset.to_le_bytes());
            extra
        } else {
            Vec::new()
        };
        self.central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        self.central.extend_from_slice(&version.to_le_bytes());
        self.central.extend_from_slice(&version.to_le_bytes());
        self.central.extend_from_slice(&member.flags.to_le_bytes());
        self.central.extend_from_slice(&member.method.to_le_bytes());
        self.central.extend_from_slice(&member.time.to_le_bytes());
        self.central.extend_from_slice(&member.date.to_le_bytes());
        self.central.extend_from_slice(&member.crc.to_le_bytes());
        self.central
            .extend_from_slice(&clamp(compressed).to_le_bytes());
        self.central
            .extend_from_slice(&clamp(member.size).to_le_bytes());
        self.central
            .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        self.central
            .extend_from_slice(&(central_extra.len() as u16).to_le_bytes());
        // Comment length, first disk, internal and external attributes.
        self.central.extend_from_slice(&[0; 10]);
        self.central.extend_from_slice(&clamp(offset).to_le_bytes());
        self.central.extend_from_slice(name_bytes);
        self.central.extend_from_slice(&central_extra);
        self.count += 1;
    }

    pub fn finish(mut self) -> Vec<u8> {
        let directory = self.out.len() as u64;
        let size = self.central.len() as u64;
        self.out.extend_from_slice(&self.central);
        let big = self.count >= 0xffff || directory >= u64::from(u32::MAX);
        if big {
            let record = self.out.len() as u64;
            self.out.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
            self.out.extend_from_slice(&44u64.to_le_bytes());
            self.out.extend_from_slice(&45u16.to_le_bytes());
            self.out.extend_from_slice(&45u16.to_le_bytes());
            self.out.extend_from_slice(&0u32.to_le_bytes());
            self.out.extend_from_slice(&0u32.to_le_bytes());
            self.out.extend_from_slice(&self.count.to_le_bytes());
            self.out.extend_from_slice(&self.count.to_le_bytes());
            self.out.extend_from_slice(&size.to_le_bytes());
            self.out.extend_from_slice(&directory.to_le_bytes());
            self.out.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
            self.out.extend_from_slice(&0u32.to_le_bytes());
            self.out.extend_from_slice(&record.to_le_bytes());
            self.out.extend_from_slice(&1u32.to_le_bytes());
        }
        let count16 = if big { 0xffff } else { self.count as u16 };
        self.out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        self.out.extend_from_slice(&0u16.to_le_bytes());
        self.out.extend_from_slice(&0u16.to_le_bytes());
        self.out.extend_from_slice(&count16.to_le_bytes());
        self.out.extend_from_slice(&count16.to_le_bytes());
        self.out
            .extend_from_slice(&(if big { u32::MAX } else { size as u32 }).to_le_bytes());
        self.out
            .extend_from_slice(&(if big { u32::MAX } else { directory as u32 }).to_le_bytes());
        self.out.extend_from_slice(&0u16.to_le_bytes());
        self.out
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

struct Member {
    method: u16,
    flags: u16,
    crc: u32,
    size: u64,
    time: u16,
    date: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = Writer::new();
        for (name, content) in members {
            writer.add(name, content);
        }
        writer.finish()
    }

    #[test]
    fn written_members_read_back() {
        let big = vec![b'x'; 100_000];
        let package = Package::open(archive(&[("a.xml", b"<a/>"), ("big", &big)])).unwrap();
        assert_eq!(package.read("a.xml").unwrap(), b"<a/>");
        assert_eq!(package.read("/BIG").unwrap(), big);
    }

    #[test]
    fn copied_members_keep_their_stored_bytes() {
        let source = Package::open(archive(&[("a.xml", &[b'y'; 5000])])).unwrap();
        let mut writer = Writer::new();
        writer.copy(&source, "a.xml").unwrap();
        let copy = Package::open(writer.finish()).unwrap();
        assert_eq!(copy.stored(0).unwrap(), source.stored(0).unwrap());
        assert_eq!(copy.read("a.xml").unwrap(), vec![b'y'; 5000]);
    }

    #[test]
    fn a_member_inflating_past_its_declared_size_is_refused() {
        let mut data = archive(&[("bomb", &[0u8; 1_000_000])]);
        // Declare one byte where the member holds a million: both headers.
        for (at, _) in data
            .clone()
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == [0x50, 0x4b, 0x03, 0x04] || *w == [0x50, 0x4b, 0x01, 0x02])
        {
            let field = if data[at + 2] == 3 { at + 22 } else { at + 24 };
            data[field..field + 4].copy_from_slice(&1u32.to_le_bytes());
        }
        let package = Package::open(data).unwrap();
        let error = package.read("bomb").unwrap_err().to_string();
        assert!(error.contains("inflates past"), "{error}");
    }

    #[test]
    fn targets_resolve_against_the_naming_part() {
        assert_eq!(
            resolve_target("word", "media/image1.png"),
            "word/media/image1.png"
        );
        assert_eq!(
            resolve_target("ppt/slides", "../slideLayouts/x.xml"),
            "ppt/slideLayouts/x.xml"
        );
        assert_eq!(
            resolve_target("xl", "/xl/worksheets/sheet1.xml"),
            "xl/worksheets/sheet1.xml"
        );
    }
}
