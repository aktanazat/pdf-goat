//! `security encrypt|decrypt|permissions|sanitize`.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

use zeroize::{Zeroize, Zeroizing};

use clap::{Arg, ArgAction, ArgMatches, Command};
use goat_common::args::{flag, optional, required};
use goat_common::paths::Published;
use goat_common::{Ctx, GoatError, Registry, Verb};
use pdf_core::{Dict, Document, Encryption, NewEncryption, NewMethod, Object, Stream};
use serde_json::{Map, Value};

use crate::doc::{self, Lib};
use crate::meta::remove_catalog_key;

pub(crate) fn register(registry: &mut Registry) {
    registry.family_verb(
        "security",
        Verb::new(
            Command::new("encrypt")
                .about("encrypt with AES-256")
                .arg(Arg::new("file").required(true))
                .arg(password_arg("password_fd", "password-fd").required(true))
                .arg(password_arg("owner_fd", "owner-fd"))
                .arg(Arg::new("output").short('o').long("output")),
            encrypt,
        )
        .exact_flags(),
    );
    registry.family_verb(
        "security",
        Verb::new(
            Command::new("decrypt")
                .about("remove encryption")
                .arg(Arg::new("file").required(true))
                .arg(password_arg("password_fd", "password-fd").required(true))
                .arg(Arg::new("output").short('o').long("output")),
            decrypt,
        )
        .exact_flags(),
    );
    registry.family_verb(
        "security",
        Verb::new(
            Command::new("permissions")
                .about("restrict printing, copying, or changes")
                .arg(Arg::new("file").required(true))
                .arg(password_arg("owner_fd", "owner-fd").required(true))
                .arg(password_arg("user_fd", "user-fd"))
                .arg(
                    Arg::new("no_print")
                        .long("no-print")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no_copy")
                        .long("no-copy")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no_modify")
                        .long("no-modify")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("output").short('o').long("output")),
            permissions,
        )
        .exact_flags(),
    );
    registry.family_verb(
        "security",
        Verb::new(
            Command::new("sanitize")
                .about(
                    "remove JavaScript, embedded or attached files, XMP metadata, and thumbnails",
                )
                .arg(Arg::new("file").required(true))
                .arg(Arg::new("output").short('o').long("output")),
            sanitize,
        ),
    );
}

fn password_arg(id: &'static str, long: &'static str) -> Arg {
    Arg::new(id)
        .long(long)
        .value_parser(clap::value_parser!(i32).range(0..))
        .help("inherited anonymous pipe or socket descriptor containing password bytes through EOF; never a password value")
}

/// The password bytes on the descriptor `key` names, read through EOF. A buffer that held
/// them is zeroized before it is freed: growth copies into a larger zeroizing buffer
/// instead of letting `Vec` reallocate.
fn password(matches: &ArgMatches, key: &str) -> Result<Zeroizing<Vec<u8>>, GoatError> {
    let fd = *required::<i32>(matches, key)?;
    if fd == 1 || fd == 2 {
        return Err(GoatError::message(
            "a password descriptor must not be stdout or stderr",
        ));
    }
    // fcntl validates an untrusted numeric descriptor before Rust takes ownership. In contrast,
    // BorrowedFd::borrow_raw would require the caller to have already proved it is open.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate < 0 {
        return Err(GoatError::message("password descriptor is not open"));
    }
    // SAFETY: fcntl returned a new, owned descriptor, closed exactly once by File.
    let mut file = unsafe { File::from_raw_fd(duplicate) };
    let kind = file
        .metadata()
        .map_err(|_| GoatError::message("cannot inspect password descriptor"))?
        .file_type();
    if !kind.is_fifo() && !kind.is_socket() {
        return Err(GoatError::message(
            "passwords must arrive through an anonymous pipe or private socket, not a file or terminal",
        ));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new([0_u8; 1024]);
    loop {
        let read = match file.read(chunk.as_mut_slice()) {
            Ok(0) => return Ok(bytes),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(GoatError::message("cannot read password descriptor")),
        };
        if bytes.capacity() - bytes.len() < read {
            let mut grown = Zeroizing::new(Vec::with_capacity(
                (bytes.len() + read).max(2 * bytes.capacity()),
            ));
            grown.extend_from_slice(&bytes);
            bytes = grown;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
}

fn distinct_descriptors(matches: &ArgMatches, first: &str, second: &str) -> Result<(), GoatError> {
    if let (Some(a), Some(b)) = (
        optional::<i32>(matches, first)?,
        optional::<i32>(matches, second)?,
    ) && a == b
    {
        return Err(GoatError::message("each password needs its own descriptor"));
    }
    Ok(())
}

/// pikepdf's `Permissions()` default: everything but `modify_assembly`.
const DEFAULT_PERMISSIONS: i32 = -1028;
/// Every permission bit set, reserved bits 1 and 2 clear.
const ALL_PERMISSIONS: i32 = -4;

fn aes256(user: &[u8], owner: &[u8], permissions: i32) -> Encryption {
    Encryption::New(NewEncryption {
        method: NewMethod::Aes256,
        user_password: user.to_vec(),
        owner_password: owner.to_vec(),
        permissions,
        encrypt_metadata: true,
    })
}

fn encrypt(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let opened = doc::open_pikepdf(required::<String>(matches, "file")?)?;
    let out = doc::new_output_path(matches, &opened.display(), "encrypted")?;
    distinct_descriptors(matches, "password_fd", "owner_fd")?;
    let password = password(matches, "password_fd")?;
    if password.is_empty() {
        return Err(GoatError::message(
            "encryption requires a nonempty user password",
        ));
    }
    let owner = optional::<i32>(matches, "owner_fd")?
        .map(|_| self::password(matches, "owner_fd"))
        .transpose()?;
    if owner.as_ref().is_some_and(|p| p.is_empty()) {
        return Err(GoatError::message(
            "an explicit owner password must not be empty",
        ));
    }
    let owner = owner.as_deref().map(Vec::as_slice).unwrap_or(&password);
    let mut options = pdf_core::SaveOptions {
        encryption: aes256(&password, owner, DEFAULT_PERMISSIONS),
        ..doc::pikepdf_save_options()
    };
    let published = save_checked(
        ctx,
        &opened.doc,
        &out,
        &mut options,
        Some((&password, owner, DEFAULT_PERMISSIONS)),
    )?;
    let mut result = doc::result("sec-encrypt", opened.inputs(), vec![out]);
    result.insert("algorithm".to_owned(), Value::String("AES-256".to_owned()));
    warn_if_in_place(&mut result, published);
    Ok(result)
}

fn decrypt(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let password = password(matches, "password_fd")?;
    let opened = doc::open_with(
        required::<String>(matches, "file")?,
        Lib::PikePdf,
        Some(&password),
    )?;
    if opened.doc.needs_password() {
        return Err(doc::invalid_password(&opened.path));
    }
    let out = doc::new_output_path(matches, &opened.display(), "decrypted")?;
    let published = save_checked(
        ctx,
        &opened.doc,
        &out,
        &mut doc::pikepdf_save_options(),
        None,
    )?;
    let mut result = doc::result("sec-decrypt", opened.inputs(), vec![out]);
    warn_if_in_place(&mut result, published);
    Ok(result)
}

fn permissions(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let opened = doc::open_pikepdf(required::<String>(matches, "file")?)?;
    let out = doc::new_output_path(matches, &opened.display(), "restricted")?;
    distinct_descriptors(matches, "owner_fd", "user_fd")?;
    let owner = password(matches, "owner_fd")?;
    if owner.is_empty() {
        return Err(GoatError::message(
            "permissions require a nonempty owner password",
        ));
    }
    let user = optional::<i32>(matches, "user_fd")?
        .map(|_| password(matches, "user_fd"))
        .transpose()?;
    let user = user.as_deref().map_or(&[][..], Vec::as_slice);
    let (no_print, no_copy, no_modify) = (
        flag(matches, "no_print")?,
        flag(matches, "no_copy")?,
        flag(matches, "no_modify")?,
    );
    let mut bits = ALL_PERMISSIONS;
    if no_print {
        bits &= !(4 | 2048);
    }
    if no_copy {
        bits &= !16;
    }
    if no_modify {
        bits &= !(8 | 32 | 256 | 1024);
    }
    let mut options = pdf_core::SaveOptions {
        encryption: aes256(user, &owner, bits),
        ..doc::pikepdf_save_options()
    };
    let published = save_checked(
        ctx,
        &opened.doc,
        &out,
        &mut options,
        Some((user, &owner, bits)),
    )?;
    let mut result = doc::result("sec-permissions", opened.inputs(), vec![out]);
    result.insert("no_print".to_owned(), Value::Bool(no_print));
    result.insert("no_copy".to_owned(), Value::Bool(no_copy));
    result.insert("no_modify".to_owned(), Value::Bool(no_modify));
    warn_if_in_place(&mut result, published);
    Ok(result)
}

/// A receipt names an output written in place, where a cut-short write leaves a partial file.
fn warn_if_in_place(result: &mut Map<String, Value>, published: Published) {
    if let Some(warning) = published.warning() {
        result.insert("warnings".to_owned(), serde_json::json!([warning]));
    }
}

fn save_checked(
    ctx: &Ctx,
    source: &Document,
    out: &str,
    options: &mut pdf_core::SaveOptions,
    passwords: Option<(&[u8], &[u8], i32)>,
) -> Result<Published, GoatError> {
    let bytes = source.save_to_bytes(options);
    if let Encryption::New(encryption) = &mut options.encryption {
        encryption.user_password.zeroize();
        encryption.owner_password.zeroize();
    }
    let mut reopened = Document::load(bytes.map_err(doc::pdf_error)?).map_err(doc::pdf_error)?;
    if let Some((user, owner, permissions)) = passwords {
        if !reopened.is_encrypted() {
            return Err(GoatError::message("candidate encryption is missing"));
        }
        reopened
            .authenticate(user)
            .map_err(|_| GoatError::message("candidate user password failed readback"))?;
        if reopened.permissions() != Some(permissions) {
            return Err(GoatError::message(
                "candidate permission bits failed readback",
            ));
        }
        reopened
            .authenticate(owner)
            .map_err(|_| GoatError::message("candidate owner password failed readback"))?;
        if owner != user && !reopened.is_owner() {
            return Err(GoatError::message(
                "candidate owner credentials failed readback",
            ));
        }
    } else if reopened.is_encrypted() {
        return Err(GoatError::message("decrypted candidate is still encrypted"));
    }
    let count = source.page_count().map_err(doc::pdf_error)?;
    if reopened.page_count().map_err(doc::pdf_error)? != count {
        return Err(GoatError::message("candidate page count failed readback"));
    }
    for index in 0..count {
        let before = source.page(index).map_err(doc::pdf_error)?;
        let after = reopened.page(index).map_err(doc::pdf_error)?;
        if before.crop_box() != after.crop_box()
            || before.media_box() != after.media_box()
            || before.rotation() != after.rotation()
        {
            return Err(GoatError::message(
                "candidate page geometry failed readback",
            ));
        }
    }
    goat_common::paths::write_new(ctx, Path::new(out), reopened.source_bytes())
}

/// A dictionary that PyMuPDF's scrub prints with `/S /JavaScript` somewhere inside.
fn mentions_javascript(object: &Object) -> bool {
    let mut found = false;
    doc::walk_direct(object, &mut |dict| {
        if dict.get_name(b"S") == Some(b"JavaScript") {
            found = true;
        }
    });
    found
}

/// Nulls every `/Metadata` entry inside `object`; true when one was found.
fn null_metadata_keys(object: &mut Object, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    let mut changed = false;
    match object {
        Object::Dict(dict) => {
            if dict.contains_key(b"Metadata") {
                dict.insert("Metadata", Object::Null);
                changed = true;
            }
            for (_, value) in dict.iter_mut() {
                changed |= null_metadata_keys(value, depth + 1);
            }
        }
        Object::Stream(stream) => {
            if stream.dict.contains_key(b"Metadata") {
                stream.dict.insert("Metadata", Object::Null);
                changed = true;
            }
        }
        Object::Array(items) => {
            for item in items {
                changed |= null_metadata_keys(item, depth + 1);
            }
        }
        _ => {}
    }
    changed
}

/// `doc.scrub(attached_files, embedded_files, javascript, xml_metadata, thumbnails)`.
fn scrub(document: &mut Document) -> Result<(), GoatError> {
    let pages = doc::pages(document)?;
    // Attached files: the embedded stream of every FileAttachment annotation becomes a blank.
    for attachment in doc::file_attachment_annotations(document, &pages) {
        let embedded = attachment
            .filespec
            .get(b"EF")
            .and_then(|ef| document.resolve_dict(ef).ok().flatten())
            .unwrap_or_default();
        for key in [&b"F"[..], b"UF"] {
            let Some(id) = embedded.get_ref(key) else {
                continue;
            };
            if let Ok(Object::Stream(mut stream)) = document.get(id) {
                stream.set_decoded(b" ".to_vec());
                document.set(id, stream);
            }
        }
    }
    // Thumbnails.
    for page in &pages {
        if let Ok(Object::Dict(mut stored)) = document.get(page.id)
            && stored.remove(b"Thumb").is_some()
        {
            document.set(page.id, stored);
        }
    }
    // Embedded files and XMP metadata at the catalog.
    document
        .set_names(b"EmbeddedFiles", Vec::new())
        .map_err(doc::pdf_error)?;
    remove_catalog_key(document, b"Metadata")?;
    // JavaScript and metadata streams anywhere in the file.
    for id in document.object_ids() {
        let Ok(mut object) = document.get(id) else {
            continue;
        };
        if mentions_javascript(&object) {
            let mut replacement = Dict::new();
            replacement.insert("S", Object::name("JavaScript"));
            replacement.insert("JS", Object::string(Vec::new()));
            document.set(id, replacement);
            continue;
        }
        if let Object::Stream(stream) = &object
            && stream.dict.has_type(b"Metadata")
        {
            document.set(id, Stream::new(Dict::new(), b"deleted".to_vec()));
            continue;
        }
        if null_metadata_keys(&mut object, 0) {
            document.set(id, object);
        }
    }
    Ok(())
}

fn sanitize(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let mut opened = doc::open(required::<String>(matches, "file")?, Lib::PyMuPdf)?;
    let out = doc::output_path(matches, &opened.display(), "sanitized")?;
    if opened.doc.needs_password() {
        return Err(GoatError::value_error("closed or encrypted doc"));
    }
    scrub(&mut opened.doc)?;
    doc::save(&opened.doc, &out, &doc::mupdf_save_options())?;
    let mut result = doc::result("sec-sanitize", opened.inputs(), vec![out]);
    result.insert(
        "removed".to_owned(),
        Value::Array(
            [
                "javascript",
                "embedded_files",
                "attached_files",
                "xml_metadata",
                "thumbnails",
            ]
            .into_iter()
            .map(|item| Value::String(item.to_owned()))
            .collect(),
        ),
    );
    Ok(result)
}
