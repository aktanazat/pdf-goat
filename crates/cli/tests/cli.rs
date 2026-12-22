//! The binary's public protocol, argument constraints, and job ledger.
//! Each run gets its own `PDF_GOAT_HOME`.

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

fn home() -> TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp home")
}

/// Runs `pdf-goat --agent args...` and returns the exit code and the printed JSON.
fn run(home: &Path, args: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .arg("--agent")
        .args(args)
        .env("PDF_GOAT_HOME", home)
        .output()
        .expect("run pdf-goat");
    let body = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    (output.status.code().expect("exit code"), body)
}

#[test]
fn usage_errors_are_rejected_before_the_ledger_is_opened() {
    let cases: &[&[&str]] = &[
        &[],
        &["nope"],
        &["office", "export", "file.docx"],
        &["office", "edit", "file.docx", "-o", "out.docx"],
        &["office", "create", "--kind", "odt", "-o", "out.odt"],
        &["jobs", "--limit", "abc"],
    ];
    for args in cases {
        let home = home();
        let (code, body) = run(home.path(), args);
        assert_eq!(code, 1, "{args:?}");
        assert_eq!(body["verb"], "pdf-goat", "{args:?}");
        assert!(body["error"].is_string(), "{args:?}");
        assert_eq!(body["ok"], false, "{args:?}");
        assert!(
            !home.path().join("ledger.db").exists(),
            "{args:?} was ledgered"
        );
    }
}

#[test]
fn a_mistyped_secret_flag_is_neither_echoed_nor_ledgered() {
    let home = home();
    let output = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .args([
            "--agent",
            "office",
            "export",
            "SRC",
            "-o",
            "OUT",
            "--passwrod",
            "review-secret-7Qx",
        ])
        .env("PDF_GOAT_HOME", home.path())
        .output()
        .expect("run pdf-goat");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1));
    let body: Value = serde_json::from_slice(&output.stdout).expect("JSON error");
    assert_eq!(body["ok"], false);
    assert!(!stdout.contains("review-secret-7Qx"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("review-secret-7Qx"));
    assert!(!home.path().join("ledger.db").exists());
}

#[test]
fn capabilities_exposes_required_office_inputs() {
    let home = home();
    let (code, body) = run(home.path(), &["capabilities", "office"]);
    assert_eq!(code, 0);
    let commands = &body["schemas"]["office"]["commands"];
    let required = |command: &str| {
        let mut names: Vec<String> = commands[command]["arguments"]
            .as_array()
            .expect("arguments")
            .iter()
            .filter(|argument| argument["required"] == true)
            .map(|argument| argument["name"].as_str().expect("argument name").to_owned())
            .collect();
        names.sort_unstable();
        names
    };
    assert_eq!(required("export"), ["file", "output"]);
    assert_eq!(required("edit"), ["file", "ops", "output"]);
    assert_eq!(required("create"), ["kind", "output"]);
    assert_eq!(required("read"), ["file"]);

    let (code, body) = run(home.path(), &["capabilities", "nope"]);
    assert_eq!(
        (code, &body["verb"], &body["ok"]),
        (1, &json!("capabilities"), &json!(false))
    );
}

#[test]
fn office_failures_are_ledgered_newest_first() {
    let home = home();
    let out = home.path().join("out.docx");
    let out = out.to_string_lossy().into_owned();
    for ops in ["not json", "[{\"op\": \"explode\"}]"] {
        let (code, body) = run(
            home.path(),
            &[
                "office", "create", "--kind", "docx", "--ops", ops, "-o", &out,
            ],
        );
        assert_eq!(code, 1);
        assert_eq!(body["verb"], "office");
        assert_eq!(body["ok"], false);
    }
    let (code, body) = run(
        home.path(),
        &["office", "export", "missing.docx", "-o", "out.pdf"],
    );
    assert_eq!((code, &body["ok"]), (1, &json!(false)));

    let (code, body) = run(home.path(), &["jobs", "--limit", "2"]);
    assert_eq!(code, 0);
    assert_eq!(body["count"], 2);
    let jobs = body["jobs"].as_array().expect("jobs");
    assert!(
        jobs[0]["id"].as_i64() > jobs[1]["id"].as_i64(),
        "newest first"
    );
    assert_eq!(
        (&jobs[1]["verb"], &jobs[1]["status"]),
        (&json!("office"), &json!("error"))
    );

    let (_, body) = run(home.path(), &["jobs", "--limit", "-1"]);
    assert_eq!(body["count"], 3, "a negative limit lists every row");
}

#[test]
fn encryption_uses_a_real_private_stdin_pipe_without_echoing_or_ledgering_the_credential() {
    use std::io::Write;
    use std::process::Stdio;

    let home = home();
    let mut builder = goat_fixtures::PdfBuilder::new();
    builder
        .page(200.0, 200.0)
        .text(30.0, 60.0, "Harmless encryption fixture");
    let source = builder.save(home.path().join("source.pdf"));
    let encrypted = home.path().join("encrypted.pdf");
    let synthetic = b"not-a-real-credential-7Qx ";
    let mut child = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .args(["--agent", "security", "encrypt"])
        .arg(&source)
        .args(["--password-fd", "0", "-o"])
        .arg(&encrypted)
        .env("PDF_GOAT_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("real CLI child");
    let mut input = child.stdin.take().expect("anonymous pipe");
    input.write_all(synthetic).expect("synthetic credential");
    drop(input);
    let output = child.wait_with_output().expect("complete output");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_slice(&output.stdout).expect("receipt");
    assert_eq!(body["ok"], true);
    assert_eq!(body["algorithm"], "AES-256");
    assert!(encrypted.exists());
    for bytes in [
        &output.stdout,
        &output.stderr,
        &std::fs::read(home.path().join("ledger.db")).expect("actual job ledger"),
    ] {
        assert!(
            !bytes
                .windows(synthetic.len() - 1)
                .any(|part| part == &synthetic[..synthetic.len() - 1])
        );
    }
    let (_, locked) = run(
        home.path(),
        &["preflight", encrypted.to_str().expect("path")],
    );
    assert_eq!(locked["needs_password"], true);
}

#[test]
fn removed_password_value_flags_are_not_accepted_as_descriptor_abbreviations() {
    for (verb, flag) in [
        ("encrypt", "--password"),
        ("decrypt", "--password"),
        ("permissions", "--owner"),
    ] {
        let home = home();
        let (code, body) = run(
            home.path(),
            &["security", verb, "does-not-need-to-exist.pdf", flag, "1234"],
        );
        assert_eq!(code, 1);
        assert_eq!(
            body["verb"], "pdf-goat",
            "obsolete flag must fail parsing, not reach the file or descriptor"
        );
        assert!(!home.path().join("ledger.db").exists());
        let (code, body) = run(
            home.path(),
            &[
                "security",
                verb,
                "does-not-need-to-exist.pdf",
                flag,
                "private-fixture-only",
            ],
        );
        assert_eq!(code, 1);
        assert!(!body.to_string().contains("private-fixture-only"));
        assert!(!home.path().join("ledger.db").exists());
    }
}

/// Runs `pdf-goat --agent args...` with `input` on a private stdin pipe.
fn piped(home: &Path, args: &[&str], input: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .arg("--agent")
        .args(args)
        .env("PDF_GOAT_HOME", home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("real CLI child");
    let mut stdin = child.stdin.take().expect("anonymous pipe");
    std::io::Write::write_all(&mut stdin, input).expect("input");
    drop(stdin);
    child.wait_with_output().expect("complete output")
}

fn source_pdf(home: &Path) -> String {
    let mut builder = goat_fixtures::PdfBuilder::new();
    builder
        .page(200.0, 200.0)
        .text(30.0, 60.0, "secret-value harmless fixture");
    builder
        .save(home.join("source.pdf"))
        .to_string_lossy()
        .into_owned()
}

fn assert_nowhere(home: &Path, output: &std::process::Output, secret: &str) {
    for bytes in [&output.stdout, &output.stderr] {
        assert!(
            !String::from_utf8_lossy(bytes).contains(secret),
            "{secret} was echoed"
        );
    }
    if let Ok(ledger) = std::fs::read(home.join("ledger.db")) {
        assert!(
            !ledger
                .windows(secret.len())
                .any(|part| part == secret.as_bytes()),
            "{secret} was ledgered"
        );
    }
}

#[test]
fn signing_takes_no_abbreviated_password_flag_and_echoes_no_value_given_for_one() {
    let home = home();
    let source = source_pdf(home.path());
    let identity = home.path().join("identity.p12");
    std::fs::write(&identity, b"read only after the password").expect("p12 stand-in");
    let secret = "Hunter2-review-secret-7Qx";
    for flag in ["--password", "--password-env"] {
        let output = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
            .args(["--agent", "security", "sign", &source, "--p12"])
            .arg(&identity)
            .args([flag, secret])
            .env("PDF_GOAT_HOME", home.path())
            .output()
            .expect("run pdf-goat");
        assert_eq!(output.status.code(), Some(1), "{flag}");
        let body: Value = serde_json::from_slice(&output.stdout).expect("JSON error");
        assert_eq!(body["ok"], false, "{flag}");
        assert_nowhere(home.path(), &output, secret);
    }
}

#[test]
fn a_password_saslprep_refuses_is_named_nowhere_in_output_or_the_ledger() {
    let home = home();
    let source = source_pdf(home.path());
    let encrypted = home.path().join("encrypted.pdf");
    let output = piped(
        home.path(),
        &[
            "security",
            "encrypt",
            &source,
            "--password-fd",
            "0",
            "-o",
            encrypted.to_str().expect("path"),
        ],
        b"bell\x07-ZqMarker-7Qx",
    );
    assert_eq!(output.status.code(), Some(1));
    let body: Value = serde_json::from_slice(&output.stdout).expect("JSON error");
    assert!(
        body["error"]
            .as_str()
            .expect("message")
            .contains("SASLprep"),
        "{body}"
    );
    assert!(
        home.path().join("ledger.db").exists(),
        "the failure is recorded"
    );
    for part in ["U+0007", "u0007", "ZqMarker"] {
        assert_nowhere(home.path(), &output, part);
    }
    assert!(!encrypted.exists());
}

#[test]
fn encryption_refuses_a_dangling_symlink_at_the_output_without_following_it() {
    let home = home();
    let source = source_pdf(home.path());
    let link = home.path().join("encrypted.pdf");
    let elsewhere = home.path().join("elsewhere");
    std::os::unix::fs::symlink(elsewhere.join("deep").join("planted.pdf"), &link)
        .expect("dangling link");
    let output = piped(
        home.path(),
        &[
            "security",
            "encrypt",
            &source,
            "--password-fd",
            "0",
            "-o",
            link.to_str().expect("path"),
        ],
        b"fixture-password",
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !elsewhere.exists(),
        "nothing is created where the link points"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("the link stays")
            .file_type()
            .is_symlink()
    );
}

#[test]
fn a_redaction_cut_short_leaves_nothing_at_the_output_and_can_run_again() {
    let home = home();
    // Samples that do not compress keep the candidate far past a one-block file size limit.
    let samples: Vec<u8> = (0..64 * 64 * 3_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut builder = goat_fixtures::PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(72.0, 72.0, "secret-value unrelated")
        .image_rgb([300.0, 300.0, 400.0, 400.0], 64, 64, &samples);
    let source = builder.save(home.path().join("source.pdf"));
    let out = home.path().join("redacted.pdf");
    // SIGXFSZ ends the process in the middle of writing the candidate.
    let cut = Command::new("/bin/sh")
        .arg("-c")
        .arg("ulimit -f 1; exec \"$0\" --agent redact \"$1\" --find secret-value -o \"$2\"")
        .arg(env!("CARGO_BIN_EXE_pdf-goat"))
        .arg(&source)
        .arg(&out)
        .env("PDF_GOAT_HOME", home.path())
        .output()
        .expect("run under a file size limit");
    assert!(!cut.status.success());
    assert!(
        std::fs::symlink_metadata(&out).is_err(),
        "a write cut short leaves nothing at -o"
    );
    let leftovers: Vec<String> = std::fs::read_dir(home.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".part"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the signal that ended the write removed its temporary file: {leftovers:?}"
    );
    let (code, body) = run(
        home.path(),
        &[
            "redact",
            source.to_str().expect("path"),
            "--find",
            "secret-value",
            "-o",
            out.to_str().expect("path"),
        ],
    );
    assert_eq!(code, 0, "{body}");
    let (code, opened) = run(home.path(), &["preflight", out.to_str().expect("path")]);
    assert_eq!(code, 0, "{opened}");
    assert_eq!(opened["ok"], true);
}

/// A volume that can neither rename without replacing nor link (exFAT) still takes the
/// output whole: an empty file of the write's own holds the name until the finished file is
/// renamed over it, so no partial file ever has the output's name; an existing output is
/// still refused.
#[cfg(target_os = "macos")]
#[test]
fn a_volume_without_exclusive_rename_or_links_takes_the_output_whole() {
    struct Mounted<'a>(&'a Path);
    impl Drop for Mounted<'_> {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(self.0)
                .output();
        }
    }
    let home = home();
    let image = home.path().join("volume.dmg");
    let created = Command::new("hdiutil")
        .args([
            "create", "-size", "20m", "-fs", "ExFAT", "-volname", "PGOAT",
        ])
        .args(["-layout", "NONE"])
        .arg(&image)
        .output()
        .expect("hdiutil create");
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let mount = home.path().join("volume");
    std::fs::create_dir(&mount).expect("mount point");
    let attached = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-mountpoint"])
        .arg(&mount)
        .arg(&image)
        .output()
        .expect("hdiutil attach");
    assert!(
        attached.status.success(),
        "{}",
        String::from_utf8_lossy(&attached.stderr)
    );
    let _mounted = Mounted(&mount);
    let mut builder = goat_fixtures::PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(72.0, 72.0, "secret-value unrelated");
    let source = builder.save(home.path().join("source.pdf"));
    let out = mount.join("redacted.pdf");
    let args = [
        "redact",
        source.to_str().expect("path"),
        "--find",
        "secret-value",
        "-o",
        out.to_str().expect("path"),
    ];
    let (code, body) = run(home.path(), &args);
    assert_eq!(code, 0, "{body}");
    let warnings: Vec<&str> = body["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .filter_map(|warning| warning.as_str())
        .collect();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("held the output's name")),
        "{body}"
    );
    assert!(
        !warnings.iter().any(|warning| warning.contains("partial")),
        "{body}"
    );
    let (code, opened) = run(home.path(), &["preflight", out.to_str().expect("path")]);
    assert_eq!((code, &opened["ok"]), (0, &json!(true)), "{opened}");
    let (code, refused) = run(home.path(), &args);
    assert_ne!(code, 0, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|error| error.contains("File exists")),
        "{refused}"
    );
    let leftovers: Vec<String> = std::fs::read_dir(&mount)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Two pages with text and an image whose samples do not compress, so every file written
/// from it runs past one block.
fn two_pages(dir: &Path) -> std::path::PathBuf {
    let samples: Vec<u8> = (0..64 * 64 * 3_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut builder = goat_fixtures::PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(72.0, 700.0, "the first page of the fixture")
        .image_rgb([300.0, 300.0, 400.0, 400.0], 64, 64, &samples);
    builder
        .page(612.0, 792.0)
        .text(72.0, 700.0, "the second page of the fixture");
    builder.save(dir.join("in.pdf"))
}

/// The names in `dir` of files a write makes while it works.
fn temporaries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(".pdf-goat.") && name.contains(".part"))
        .collect()
}

/// `args` with `IN` replaced by `input` and `OUT` by `out`; an extension after `OUT`, as in
/// `OUT.aiff`, is added to `out` unless `out` is the input.
fn fill(args: &[&str], input: &Path, out: &Path) -> Vec<String> {
    args.iter()
        .map(|arg| match arg.strip_prefix("OUT") {
            Some(_) if out == input => input.to_string_lossy().into_owned(),
            Some(extension) => format!("{}{extension}", out.display()),
            None if *arg == "IN" => input.to_string_lossy().into_owned(),
            None => (*arg).to_owned(),
        })
        .collect()
}

fn run_owned(home: &Path, args: &[String]) -> (i32, Value) {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run(home, &args)
}

/// A verb writing one file at `-o` (`OUT` in `args`, its input `IN`) writes only a new file:
/// given its own input it refuses and leaves the input as it was; cut short by the file size
/// limit, when `cut`, it leaves nothing at `-o` and no temporary file; run to the end, it
/// leaves its output and no temporary file. `input` names a file in `home`.
fn writes_only_a_new_file(home: &Path, input: &Path, args: &[&str], cut: bool) {
    let verb = args[..2].join(" ");
    let extension = args
        .iter()
        .find_map(|arg| arg.strip_prefix("OUT"))
        .unwrap_or_default();
    let before = std::fs::read(input).expect("input");
    let (code, body) = run_owned(home, &fill(args, input, input));
    assert_ne!(code, 0, "{verb}: -o its own input: {body}");
    assert!(
        std::fs::read(input).expect("input") == before,
        "{verb}: -o its own input changed it"
    );
    if cut {
        let out = home.join("cut.out");
        let cut = Command::new("/bin/sh")
            .arg("-c")
            .arg("ulimit -f 1; exec \"$0\" --agent \"$@\"")
            .arg(env!("CARGO_BIN_EXE_pdf-goat"))
            .args(fill(args, input, &out))
            .env("PDF_GOAT_HOME", home)
            .output()
            .expect("run under a file size limit");
        assert!(!cut.status.success(), "{verb}: the cut write finished");
        let at = format!("{}{extension}", out.display());
        assert!(
            std::fs::symlink_metadata(&at).is_err(),
            "{verb}: a write cut short left a file at -o"
        );
        assert_eq!(temporaries(home), Vec::<String>::new(), "{verb}: cut short");
    }
    let out = home.join(format!("out-{}", args[..2].join("-")));
    let (code, body) = run_owned(home, &fill(args, input, &out));
    assert_eq!(code, 0, "{verb}: {body}");
    assert!(
        Path::new(&format!("{}{extension}", out.display())).is_file(),
        "{verb}: no output"
    );
    assert_eq!(temporaries(home), Vec::<String>::new(), "{verb}: finished");
}

/// A verb writing files into the directory `-o` names (`OUT` in `args`) leaves a file there
/// that has a name it writes as it was and refuses; into an empty directory it writes its
/// files and no temporary file.
fn writes_only_new_files_in(home: &Path, input: &Path, args: &[&str]) {
    let verb = args[..2].join(" ");
    let fresh = home.join("fresh");
    std::fs::create_dir(&fresh).expect("directory");
    let (code, body) = run_owned(home, &fill(args, input, &fresh));
    assert_eq!(code, 0, "{verb}: {body}");
    let names: Vec<String> = std::fs::read_dir(&fresh)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(!names.is_empty(), "{verb}: wrote nothing");
    assert_eq!(
        temporaries(&fresh),
        Vec::<String>::new(),
        "{verb}: finished"
    );
    let taken = home.join("taken");
    std::fs::create_dir(&taken).expect("directory");
    let own = taken.join(&names[0]);
    std::fs::write(&own, b"the user's own file").expect("own file");
    let (code, body) = run_owned(home, &fill(args, input, &taken));
    assert_ne!(code, 0, "{verb}: a taken name: {body}");
    assert_eq!(
        std::fs::read(&own).expect("own file"),
        b"the user's own file",
        "{verb}: replaced a file it did not make"
    );
    assert_eq!(temporaries(&taken), Vec::<String>::new(), "{verb}: refused");
}

#[test]
fn accessibility_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = ["accessibility", "set", "IN", "--title", "T", "-o", "OUT"];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

#[test]
fn annotate_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = [
        "annotate",
        "rect",
        "IN",
        "--rect",
        "10,10,50,50",
        "-o",
        "OUT",
    ];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

#[test]
fn bookmarks_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    writes_only_a_new_file(
        home.path(),
        &input,
        &["bookmarks", "clear", "IN", "-o", "OUT"],
        true,
    );
}

#[test]
fn compare_writes_only_new_files() {
    let home = home();
    let input = two_pages(home.path());
    let args = ["compare", "visual", "IN", "IN", "-o", "OUT"];
    writes_only_new_files_in(home.path(), &input, &args);
}

#[test]
fn convert_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    writes_only_a_new_file(
        home.path(),
        &input,
        &["convert", "html", "IN", "-o", "OUT"],
        true,
    );
    // `say` writes the audio itself, to a temporary file named like the output.
    if std::path::Path::new("/usr/bin/say").exists() {
        let args = ["convert", "audio", "IN", "-o", "OUT.aiff"];
        writes_only_a_new_file(home.path(), &input, &args, true);
    }
}

#[test]
fn edit_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = [
        "edit", "add-text", "IN", "--text", "hi", "--at", "72,72", "-o", "OUT",
    ];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

#[test]
fn form_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = [
        "form",
        "create-text",
        "IN",
        "--name",
        "field",
        "--rect",
        "10,10,50,50",
        "-o",
        "OUT",
    ];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

#[test]
fn get_writes_only_new_files() {
    let home = home();
    let input = two_pages(home.path());
    writes_only_new_files_in(home.path(), &input, &["get", "images", "IN", "-o", "OUT"]);
}

#[test]
fn links_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = [
        "links",
        "add",
        "IN",
        "--rect",
        "10,10,50,50",
        "--uri",
        "https://example.com",
        "-o",
        "OUT",
    ];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

#[test]
fn meta_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    writes_only_a_new_file(
        home.path(),
        &input,
        &["meta", "strip", "IN", "-o", "OUT"],
        true,
    );
}

#[test]
fn office_writes_only_a_new_file() {
    let home = home();
    let document = home.path().join("document.docx");
    let ops = r#"[{"op": "insert_paragraph", "text": "A paragraph long enough to need more than one block of output once it is drawn on a page."}]"#;
    let (code, body) = run(
        home.path(),
        &[
            "office",
            "create",
            "--kind",
            "docx",
            "--ops",
            ops,
            "-o",
            document.to_str().expect("path"),
        ],
    );
    assert_eq!(code, 0, "{body}");
    for args in [
        &["office", "export", "IN", "-o", "OUT.pdf"][..],
        &["convert", "from-office", "IN", "-o", "OUT.pdf"],
        &["office", "edit", "IN", "--ops", "[]", "-o", "OUT.docx"],
    ] {
        // Its own input is refused; so is a name already taken.
        writes_only_a_new_file(home.path(), &document, args, true);
        let extension = args
            .last()
            .and_then(|out| out.strip_prefix("OUT"))
            .expect("OUT");
        let taken = home.path().join(format!("taken{extension}"));
        std::fs::write(&taken, b"the user's own file").expect("own file");
        let (code, body) = run_owned(
            home.path(),
            &fill(args, &document, &home.path().join("taken")),
        );
        assert_ne!(code, 0, "{body}");
        assert_eq!(
            std::fs::read(&taken).expect("own file"),
            b"the user's own file"
        );
        assert_eq!(temporaries(home.path()), Vec::<String>::new());
    }
}

#[test]
fn optimize_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    writes_only_a_new_file(
        home.path(),
        &input,
        &["optimize", "reduce", "IN", "-o", "OUT"],
        true,
    );
}

#[test]
fn pages_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    writes_only_a_new_file(
        home.path(),
        &input,
        &["pages", "blank", "IN", "-o", "OUT"],
        true,
    );
}

#[test]
fn security_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = ["security", "sanitize", "IN", "-o", "OUT"];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

#[test]
fn transcript_writes_only_a_new_file() {
    let home = home();
    let input = two_pages(home.path());
    let args = ["transcript", "read", "IN", "-o", "OUT"];
    writes_only_a_new_file(home.path(), &input, &args, true);
}

/// The commands outside a family, one by one.
#[test]
fn every_top_level_writer_writes_only_new_files() {
    let home = home();
    let input = two_pages(home.path());
    let markdown = home.path().join("in.md");
    std::fs::write(
        &markdown,
        "# A heading\n\nA paragraph long enough to fill a page with some text.\n",
    )
    .expect("markdown");
    let html = home.path().join("in.html");
    std::fs::write(&html, "<h1>A heading</h1><p>A paragraph.</p>").expect("html");
    for (args, cut) in [
        (&["compress", "IN", "-o", "OUT"][..], true),
        (&["merge", "IN", "IN", "-o", "OUT"], true),
        (&["rotate", "IN", "--deg", "90", "-o", "OUT"], true),
        (&["reorder", "IN", "--order", "2,1", "-o", "OUT"], true),
        (&["delete", "IN", "--pages", "2", "-o", "OUT"], true),
        (&["extract", "IN", "--pages", "1", "-o", "OUT"], true),
        (&["repair", "IN", "-o", "OUT"], true),
        (&["watermark", "IN", "--text", "W", "-o", "OUT"], true),
        (&["overlay", "IN", "IN", "-o", "OUT"], true),
        (&["attach", "IN", "IN", "-o", "OUT"], true),
        (&["redact", "IN", "--find", "second", "-o", "OUT"], true),
        // A few hundred bytes of text: shorter than the one block the limit allows.
        (&["text", "IN", "-o", "OUT"], false),
    ] {
        writes_only_a_new_file(home.path(), &input, args, cut);
    }
    for (source, args) in [
        (&markdown, &["from-md", "IN", "-o", "OUT"][..]),
        (&html, &["from-html", "IN", "-o", "OUT"]),
    ] {
        writes_only_a_new_file(home.path(), source, args, true);
    }
    for args in [
        &["render", "IN", "-o", "OUT"][..],
        &["split", "IN", "-o", "OUT"],
    ] {
        let dir = tempfile::tempdir_in(home.path()).expect("directory");
        writes_only_new_files_in(dir.path(), &input, args);
    }
}

/// A file in `dir` of `objects`, numbered from 1 in order (object 1 is the catalog), with
/// its cross-reference table.
fn raw_pdf(dir: &Path, name: &str, objects: &[Vec<u8>]) -> String {
    let mut data = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(data.len());
        data.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        data.extend_from_slice(body);
        data.extend_from_slice(b"\nendobj\n");
    }
    let xref = data.len();
    data.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        data.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    data.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    let path = dir.join(name);
    std::fs::write(&path, data).expect("raw file");
    path.to_string_lossy().into_owned()
}

fn raw_stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

/// A one-page file whose page draws form `A`, made by `forms` from the next free number.
fn page_drawing(dir: &Path, name: &str, forms: impl FnOnce(usize) -> Vec<Vec<u8>>) -> String {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        Vec::new(),
    ];
    objects.extend(forms(4));
    let top = objects.len();
    objects.push(raw_stream("", b"/A Do"));
    objects[2] = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {} 0 R \
         /Resources << /XObject << /A {top} 0 R >> >> >>",
        top + 1
    )
    .into_bytes();
    raw_pdf(dir, name, &objects)
}

#[test]
fn bookmarks_seventy_levels_deep_are_all_listed() {
    // Deeper than the 64 levels outlines were read to.
    let home = home();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_vec(),
        b"<< /Type /Outlines /First 5 0 R /Last 5 0 R /Count 70 >>".to_vec(),
    ];
    for level in 1..=70 {
        let number = 4 + level;
        let child = if level < 70 {
            format!("/First {0} 0 R /Last {0} 0 R /Count 1", number + 1)
        } else {
            String::new()
        };
        objects.push(
            format!(
                "<< /Title (level {level}) /Parent {} 0 R {child} /Dest [3 0 R /Fit] >>",
                number - 1
            )
            .into_bytes(),
        );
    }
    let file = raw_pdf(home.path(), "outline.pdf", &objects);
    let (code, body) = run(home.path(), &["get", "bookmarks", &file]);
    assert_eq!(code, 0, "{body}");
    assert_eq!(body["count"], 70, "{body}");
    assert_eq!(body["bookmarks"][69]["level"], 70, "{body}");
}

#[test]
fn a_field_a_hundred_and_fifty_parents_deep_is_listed() {
    // More parents than the 128 a field's chain was followed to.
    let home = home();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [154 0 R] >>".to_vec(),
    ];
    for depth in 0..150 {
        let number = 4 + depth;
        let parent = if depth > 0 {
            format!("/Parent {} 0 R", number - 1)
        } else {
            String::new()
        };
        objects
            .push(format!("<< /T (f{depth}) {parent} /Kids [{} 0 R] >>", number + 1).into_bytes());
    }
    objects.push(
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (leaf) /Parent 153 0 R \
          /Rect [10 10 100 30] /P 3 0 R /V (value) >>"
            .to_vec(),
    );
    let file = raw_pdf(home.path(), "fields.pdf", &objects);
    let (code, body) = run(home.path(), &["form", "list", &file]);
    assert_eq!(code, 0, "{body}");
    let name = body["fields"][0]["name"].as_str().expect("a field");
    assert!(
        name.starts_with("f0.f1.") && name.ends_with(".f149.leaf"),
        "{name}"
    );
}

#[test]
fn a_font_seventy_forms_deep_is_listed() {
    // Deeper than the 64 forms resources were walked to.
    let home = home();
    let file = page_drawing(home.path(), "forms.pdf", |first| {
        let mut forms = vec![
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_vec(),
            raw_stream(
                &format!(
                    "/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /Font << /F1 {first} 0 R >> >>"
                ),
                b"BT /F1 12 Tf 10 10 Td (deep) Tj ET",
            ),
        ];
        for _ in 0..70 {
            let below = first + forms.len() - 1;
            forms.push(raw_stream(
                &format!(
                    "/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /XObject << /A {below} 0 R >> >>"
                ),
                b"/A Do",
            ));
        }
        forms
    });
    let (code, body) = run(home.path(), &["get", "fonts", &file]);
    assert_eq!(code, 0, "{body}");
    assert_eq!(body["fonts"][0]["name"], "Courier", "{body}");
}

#[test]
fn forty_nested_transparency_groups_render() {
    // More than the 32 layers a render held.
    let home = home();
    let file = page_drawing(home.path(), "groups.pdf", |first| {
        let group =
            "/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Group << /S /Transparency >>";
        let mut forms = vec![raw_stream(group, b"1 0 0 rg 0 0 200 200 re f")];
        for _ in 0..40 {
            let below = first + forms.len() - 1;
            forms.push(raw_stream(
                &format!("{group} /Resources << /XObject << /A {below} 0 R >> >>"),
                b"/A Do",
            ));
        }
        forms
    });
    let out = home.path().join("pages");
    std::fs::create_dir(&out).expect("directory");
    let (code, body) = run(
        home.path(),
        &[
            "render",
            &file,
            "--dpi",
            "18",
            "-o",
            out.to_str().expect("path"),
        ],
    );
    assert_eq!(code, 0, "{body}");
}

/// Runs `pdf-goat --agent args...`, waits for a line of its stderr that contains `cue`, sends
/// it `signal`, and returns how it ended with the stderr lines read until then.
fn interrupted(
    home: &Path,
    args: &[&std::ffi::OsStr],
    cue: &str,
    signal: libc::c_int,
) -> (std::process::ExitStatus, Vec<String>) {
    use std::io::BufRead;
    let mut child = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .arg("--agent")
        .args(args)
        .env("PDF_GOAT_HOME", home)
        .env("GOAT_P12_PASSWORD", "secret")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run pdf-goat");
    let stderr = std::io::BufReader::new(child.stderr.take().expect("stderr"));
    let (mut lines, mut signaled) = (Vec::new(), false);
    for line in stderr.lines() {
        let line = line.expect("stderr line");
        let seen = line.contains(cue);
        lines.push(line);
        if seen && !signaled {
            let pid = libc::pid_t::try_from(child.id()).expect("pid");
            // SAFETY: kill has no preconditions; `pid` is the child, which has not been
            // waited for yet.
            unsafe { libc::kill(pid, signal) };
            signaled = true;
        }
    }
    (child.wait().expect("wait"), lines)
}

/// A page tiled with a 0.05 pt square every 0.1 pt: about 48 million tiles to draw.
fn slow_page(dir: &Path) -> std::path::PathBuf {
    let path = raw_pdf(
        dir,
        "slow.pdf",
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] /Contents 4 0 R /Resources << /Pattern << /P 5 0 R >> >> >>".to_vec(),
            raw_stream("", b"/Pattern cs /P scn 0 0 600 800 re f"),
            raw_stream(
                "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 0.05 0.05] /XStep 0.1 /YStep 0.1 /Resources << >>",
                b"0 0 0.05 0.05 re f",
            ),
        ],
    );
    std::path::PathBuf::from(path)
}

#[test]
fn a_render_that_runs_long_reports_progress_and_ctrl_c_leaves_nothing() {
    // Drawing every tile takes minutes; past two seconds the run says how far it has come,
    // and Ctrl-C (SIGINT) then ends it with no image and no temporary file in the output
    // directory.
    use std::os::unix::process::ExitStatusExt;
    let home = home();
    let input = slow_page(home.path());
    let out = home.path().join("pages");
    let (status, lines) = interrupted(
        home.path(),
        &[
            "render".as_ref(),
            input.as_os_str(),
            "-o".as_ref(),
            out.as_os_str(),
        ],
        "pages done after",
        libc::SIGINT,
    );
    assert_eq!(status.signal(), Some(libc::SIGINT), "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("pdf-goat: 0 of 1 pages done after")),
        "{lines:?}"
    );
    let left: Vec<_> = std::fs::read_dir(&out)
        .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_signature_waiting_on_its_time_stamp_says_so_and_sigterm_leaves_nothing() {
    // The time-stamp authority takes the request and never answers. The run names each
    // request as it starts, and SIGTERM then ends it with no signed file and no temporary
    // file beside it.
    use std::os::unix::process::ExitStatusExt;
    let home = home();
    let input = two_pages(home.path());
    let made = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
        ])
        .args([
            "-subj",
            "/CN=Goat Progress",
            "-keyout",
            "key.pem",
            "-out",
            "cert.pem",
        ])
        .current_dir(home.path())
        .output()
        .expect("openssl");
    assert!(made.status.success(), "{made:?}");
    let exported = Command::new("openssl")
        .args(["pkcs12", "-export", "-inkey", "key.pem", "-in", "cert.pem"])
        .args(["-out", "id.p12", "-passout", "pass:secret"])
        .current_dir(home.path())
        .output()
        .expect("openssl");
    assert!(exported.status.success(), "{exported:?}");
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let url = format!("http://{}/", silent.local_addr().expect("address"));
    let held = std::thread::spawn(move || silent.accept().map(|(stream, _)| stream));
    let out = home.path().join("signed.pdf");
    let p12 = home.path().join("id.p12");
    let (status, lines) = interrupted(
        home.path(),
        &[
            "security".as_ref(),
            "sign".as_ref(),
            input.as_os_str(),
            "--p12".as_ref(),
            p12.as_os_str(),
            "--password-env".as_ref(),
            "GOAT_P12_PASSWORD".as_ref(),
            "--tsa".as_ref(),
            url.as_ref(),
            "-o".as_ref(),
            out.as_os_str(),
        ],
        &format!("asking {url}"),
        libc::SIGTERM,
    );
    drop(held);
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{lines:?}");
    assert!(!out.exists(), "a signed file was left");
    assert_eq!(temporaries(home.path()), Vec::<String>::new());
}

#[test]
fn ocr_that_runs_long_reports_progress_and_sigterm_leaves_nothing() {
    // Reading eight pages again takes Vision many seconds; past two the run says how far it
    // has come, and SIGTERM then ends it with no output and no temporary file. The processes
    // that read the pages hold its stderr, so they have ended too once that has.
    use std::os::unix::process::ExitStatusExt;
    let home = home();
    let mut builder = goat_fixtures::PdfBuilder::new();
    for page in 1..=8 {
        builder.page(612.0, 792.0).text(
            72.0,
            700.0,
            &format!("page {page} of a document read again"),
        );
    }
    let input = builder.save(home.path().join("pages.pdf"));
    let out = home.path().join("read.pdf");
    let (status, lines) = interrupted(
        home.path(),
        &[
            "convert".as_ref(),
            "ocr".as_ref(),
            input.as_os_str(),
            "--force".as_ref(),
            "-o".as_ref(),
            out.as_os_str(),
        ],
        "pages done after",
        libc::SIGTERM,
    );
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{lines:?}");
    assert!(!out.exists(), "an output was left");
    assert_eq!(temporaries(home.path()), Vec::<String>::new());
}

#[test]
fn the_text_say_reads_aloud_never_sits_in_a_file() {
    // `say` gets the text on its standard input: a file holding the document's text in the
    // temporary directory outlived a kill. This `say` writes what its temporary directory
    // held while it ran, then the text it was given.
    let home = home();
    let tools = home.path().join("tools");
    let scratch = home.path().join("tmp");
    std::fs::create_dir(&tools).expect("directory");
    std::fs::create_dir(&scratch).expect("directory");
    let script = tools.join("say");
    std::fs::write(
        &script,
        "#!/bin/sh
out=\nfrom=\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) out=$2; shift 2;; \
         -f) from=$2; shift 2;; *) shift;; esac; done
\
         { echo \"held: $(ls -A \"$TMPDIR\")\"; if [ \"$from\" = - ]; then cat; else cat \"$from\"; fi; } \
         > \"$out\"
",
    )
    .expect("script");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let input = two_pages(home.path());
    let out = home.path().join("spoken.aiff");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .args(["--agent", "convert", "audio"])
        .arg(&input)
        .arg("-o")
        .arg(&out)
        .env("PDF_GOAT_HOME", home.path())
        .env("PATH", path)
        .env("TMPDIR", &scratch)
        .output()
        .expect("run pdf-goat");
    let body: Value = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    assert_eq!(body["ok"], true, "{body}");
    let spoken = std::fs::read_to_string(&out).expect("output");
    assert_eq!(
        spoken,
        "held: \nthe first page of the fixture\n\nthe second page of the fixture"
    );
}

#[test]
fn a_failing_say_is_quoted_whole() {
    // `say` fails with 300 characters of messages: the error used to keep the first 200.
    let home = home();
    let tools = home.path().join("tools");
    std::fs::create_dir(&tools).expect("directory");
    let script = tools.join("say");
    let message = format!("{}the-end", "x".repeat(293));
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho '{message}' >&2\nexit 1\n"),
    )
    .expect("script");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let input = two_pages(home.path());
    let out = home.path().join("spoken.aiff");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .args(["--agent", "convert", "audio"])
        .arg(&input)
        .arg("-o")
        .arg(&out)
        .env("PDF_GOAT_HOME", home.path())
        .env("PATH", path)
        .output()
        .expect("run pdf-goat");
    let body: Value = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["error"], format!("say failed: {message}"), "{body}");
    assert!(!out.exists());
}

#[test]
fn a_device_or_a_pipe_given_as_the_input_is_refused_at_once() {
    // /dev/zero never ends, and a pipe nobody writes to never answers: reading either used to
    // fill memory or wait forever.
    let home = home();
    let fifo = home.path().join("pipe");
    let name = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("path");
    // SAFETY: `name` is a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo");
    for input in ["/dev/zero", fifo.to_str().expect("path")] {
        let (code, body) = run(home.path(), &["text", input]);
        assert_eq!(code, 1, "{input}: {body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|error| error.contains("is not a regular file")),
            "{input}: {body}"
        );
    }
}

#[test]
fn a_command_that_writes_nothing_still_removes_what_a_killed_write_left() {
    // A decrypted temporary file a run killed outright left used to stay until some later
    // command wrote a file.
    let home = home();
    let journals = home.path().join("writes");
    std::fs::create_dir_all(&journals).expect("journals");
    let left = home.path().join(".pdf-goat.1.0123456789abcdef.part");
    std::fs::write(&left, b"%PDF-1.7 decrypted pages").expect("left");
    let hex: String = left
        .to_str()
        .expect("path")
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    std::fs::write(journals.join("1.0.journal"), format!("made {hex}\n")).expect("journal");
    let source = source_pdf(home.path());
    let (code, body) = run(home.path(), &["info", &source]);
    assert_eq!(code, 0, "{body}");
    assert!(!left.exists(), "the killed write's temporary file stays");
    assert!(!journals.join("1.0.journal").exists(), "the journal stays");
}

fn text_pdf(home: &Path, texts: &[&str]) -> String {
    let path = home.join("text.pdf");
    std::fs::write(&path, goat_fixtures::text_pages(texts)).expect("write a PDF");
    path.to_string_lossy().into_owned()
}

#[test]
fn plain_prints_the_text_alone_and_output_flags_stand_anywhere() {
    let home = home();
    let source = text_pdf(home.path(), &["one hit here", "two"]);
    let plain = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .args(["search", &source, "hit", "--plain"])
        .env("PDF_GOAT_HOME", home.path())
        .output()
        .expect("run pdf-goat");
    let text = String::from_utf8(plain.stdout).expect("UTF-8");
    assert!(text.starts_with("1 hit(s)\n  p1  ["), "{text}");
    assert!(text.ends_with("]  one hit here\n"), "{text}");
    let late = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .args(["count", &source, "--agent"])
        .env("PDF_GOAT_HOME", home.path())
        .output()
        .expect("run pdf-goat");
    let value: Value = serde_json::from_slice(&late.stdout).expect("JSON on stdout");
    assert_eq!(value["pages"], 2);
}

/// A usage error says what to type instead, and repeats nothing that might be a value.
#[test]
fn usage_errors_name_the_option_and_what_was_meant() {
    let home = home();
    let cases: &[(&[&str], &str)] = &[
        (
            &["ocr", "scan.pdf"],
            "no such command; did you mean convert ocr?",
        ),
        (
            &["convert", "dox", "a.pdf"],
            "no such convert command; did you mean convert docx?",
        ),
        (
            &["text", "a.pdf", "--pgaes", "3"],
            "text takes no --pgaes; did you mean --pages? It takes <file>, ",
        ),
        (
            &["text", "a.pdf", "--pasword", "--hunter-two"],
            "text takes no --pasword. It takes <file>, ",
        ),
        (
            &["text", "a.pdf", "--hunter2=x", "s3cret"],
            "text was given an argument it does not take. It takes <file>, ",
        ),
    ];
    for (args, expected) in cases {
        let (code, body) = run(home.path(), args);
        assert_eq!(code, 1, "{args:?}");
        let error = body["error"].as_str().expect("an error");
        assert!(error.starts_with(expected), "{args:?}: {error}");
        assert!(
            !error.contains("hunter") && !error.contains("s3cret"),
            "{error}"
        );
    }
}

#[test]
fn capabilities_of_more_than_a_command_says_there_is_nothing_under_it() {
    let home = home();
    let (code, body) = run(home.path(), &["capabilities", "convert", "ocr", "more"]);
    assert_eq!(
        (code, &body["error"]),
        (1, &json!("ocr has no commands under it"))
    );
    let (code, body) = run(home.path(), &["capabilities", "convert ocr"]);
    assert_eq!(code, 0, "{body}");
    assert!(body["schemas"]["convert ocr"].is_object(), "{body}");
}

#[test]
fn a_sheet_holds_the_pages_asked_for_and_says_where() {
    let home = home();
    let source = text_pdf(home.path(), &["one", "two", "three", "four"]);
    let outdir = home.path().join("sheet");
    let (code, body) = run(
        home.path(),
        &[
            "render",
            &source,
            "--pages",
            "2-",
            "--sheet",
            "2",
            "-o",
            &outdir.to_string_lossy(),
        ],
    );
    assert_eq!(code, 0, "{body}");
    let cells = body["cells"].as_array().expect("cells");
    let pages: Vec<&Value> = cells.iter().map(|cell| &cell["page"]).collect();
    assert_eq!(pages, [2, 3, 4]);
    let corner = |cell: usize| {
        (
            cells[cell]["rect"][0].as_i64(),
            cells[cell]["rect"][1].as_i64(),
        )
    };
    assert_eq!(corner(0).1, corner(1).1, "one row");
    assert_eq!(corner(0).0, corner(2).0, "the next row begins at the left");
    assert!(corner(2).1 > corner(0).1);
    let sheet = std::fs::read(body["outputs"][0].as_str().expect("sheet")).expect("read sheet");
    assert!(sheet.starts_with(b"\x89PNG"));
}
