use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use goat_common::paths::{new_output, write_new};
use goat_common::selection::{coordinates, require_sha256, sha256};

#[test]
fn exact_targets_are_bound_to_complete_source_bytes() {
    let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(sha256(b"abc"), digest);
    assert_eq!(require_sha256(b"abc", digest).expect("same source"), digest);
    assert!(require_sha256(b"abcd", digest).is_err());
    assert!(require_sha256(b"abc", &digest[..32]).is_err());
    assert!(require_sha256(b"abc", &"z".repeat(64)).is_err());
    assert_eq!(
        coordinates::<4>("2:1.25,2,3,4").expect("complete region"),
        (1, [1.25, 2.0, 3.0, 4.0])
    );
    for value in [
        "0:1,2,3,4",
        "1:1,2,3",
        "1:1,2,3,4,5",
        "1:inf,2,3,4",
        "1:NaN,2,3,4",
    ] {
        assert!(coordinates::<4>(value).is_err(), "{value}");
    }
}

#[test]
fn a_new_candidate_never_replaces_an_existing_file_or_source_alias() {
    let dir = tempfile::tempdir().expect("private fixture directory");
    let source = dir.path().join("source.pdf");
    fs::write(&source, b"unchanged source fixture").expect("source");
    let hard = dir.path().join("hard.pdf");
    let soft = dir.path().join("soft.pdf");
    let dangling = dir.path().join("dangling.pdf");
    let elsewhere = dir.path().join("elsewhere");
    fs::hard_link(&source, &hard).expect("hard link");
    symlink(&source, &soft).expect("symlink");
    symlink(elsewhere.join("planted.pdf"), &dangling).expect("dangling symlink");
    for path in [&source, &hard, &soft] {
        write_new(path, b"replacement must fail").expect_err("no overwrite");
        assert_eq!(
            fs::read(path).expect("original bytes"),
            b"unchanged source fixture"
        );
    }
    // The output's own name is never resolved, so a link there is refused, not followed.
    let output = new_output(dangling.to_str().expect("path")).expect("output path");
    assert_eq!(
        output,
        dir.path()
            .canonicalize()
            .expect("directory")
            .join("dangling.pdf")
    );
    write_new(&output, b"must not land at the link's target").expect_err("no follow");
    assert!(!elsewhere.exists());
    let candidate = dir.path().join("candidate.pdf");
    write_new(&candidate, b"complete synthetic candidate").expect("new candidate");
    assert_eq!(
        fs::read(&candidate).expect("read candidate"),
        b"complete synthetic candidate"
    );
    // Refused and completed writes leave no temporary file behind.
    let mut names: Vec<_> = fs::read_dir(dir.path())
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "candidate.pdf",
            "dangling.pdf",
            "hard.pdf",
            "soft.pdf",
            "source.pdf"
        ]
    );
    assert_eq!(
        fs::metadata(&candidate)
            .expect("permissions")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn any_name_the_volume_allows_can_be_published() {
    let dir = tempfile::tempdir().expect("private fixture directory");
    // 250 bytes: within the 255-byte name limit, but not with a long temporary suffix added.
    let output = dir.path().join(format!("{}.pdf", "n".repeat(246)));
    write_new(&output, b"complete synthetic candidate").expect("a long name");
    assert_eq!(
        fs::read(&output).expect("published"),
        b"complete synthetic candidate"
    );
}

#[test]
fn temporaries_that_killed_runs_left_are_removed_by_the_next_publish() {
    let dir = tempfile::tempdir().expect("private fixture directory");
    let mut child = std::process::Command::new("/usr/bin/true")
        .spawn()
        .expect("a process that ends");
    let dead = child.id();
    child.wait().expect("ended");
    let live = std::os::unix::process::parent_id();
    let stale = [
        format!(".pdf-goat.{dead}.0.part"),
        // The name earlier versions gave their temporary files.
        format!(".secret.pdf.{dead}-1700000000000000000-0.part"),
    ];
    let kept = [
        format!(".pdf-goat.{live}.0.part"),
        format!(".pdf-goat.{dead}.0.part.bak"),
        "notes.part".to_owned(),
    ];
    for name in stale.iter().chain(&kept) {
        fs::write(dir.path().join(name), b"plaintext a killed run left").expect("leftover");
    }
    write_new(&dir.path().join("candidate.pdf"), b"complete").expect("publish");
    let mut names: Vec<String> = fs::read_dir(dir.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("name")
        })
        .collect();
    names.sort();
    let mut expected: Vec<String> = kept.to_vec();
    expected.push("candidate.pdf".to_owned());
    expected.sort();
    assert_eq!(names, expected);
}
