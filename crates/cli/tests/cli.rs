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
        &[
            "office",
            "run",
            "job.py",
            "--input",
            "file.docx",
            "--new",
            "writer",
        ],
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
fn capabilities_exposes_required_and_exclusive_office_inputs() {
    let home = home();
    let (code, body) = run(home.path(), &["capabilities", "office"]);
    assert_eq!(code, 0);
    let commands = &body["schemas"]["office"]["commands"];
    let group = &commands["run"]["mutually_exclusive_groups"][0];
    assert_eq!(group["required"], true);
    let mut choices: Vec<_> = group["arguments"]
        .as_array()
        .expect("exclusive inputs")
        .iter()
        .map(|value| value.as_str().expect("argument name"))
        .collect();
    choices.sort_unstable();
    assert_eq!(choices, ["file", "new"]);
    let mut required: Vec<_> = commands["export"]["arguments"]
        .as_array()
        .expect("export arguments")
        .iter()
        .filter(|argument| argument["required"] == true)
        .map(|argument| argument["name"].as_str().expect("argument name"))
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["file", "output"]);

    let (code, body) = run(home.path(), &["capabilities", "nope"]);
    assert_eq!(
        (code, &body["verb"], &body["ok"]),
        (1, &json!("capabilities"), &json!(false))
    );
}

#[test]
fn office_rejects_a_non_positive_timeout_and_ledgers_the_failure() {
    let home = home();
    let script = home.path().join("job.py");
    std::fs::write(&script, "pass\n").expect("script");
    let script = script.to_string_lossy().into_owned();
    for timeout in ["0", "-5"] {
        let (code, body) = run(
            home.path(),
            &[
                "office",
                "run",
                &script,
                "--new",
                "writer",
                "--timeout",
                timeout,
            ],
        );
        assert_eq!(code, 1);
        assert_eq!(body["verb"], "office");
        assert_eq!(body["ok"], false);
    }
    let (code, body) = run(
        home.path(),
        &["office", "run", "missing.py", "--new", "writer"],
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
