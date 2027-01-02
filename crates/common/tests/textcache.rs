//! The text cache through its public API; corruption is injected with raw SQL.

use std::path::{Path, PathBuf};

use goat_common::textcache::{Cache, DocumentKey, Form, PageEntry, WordColumns};
use rusqlite::Connection;
use tempfile::TempDir;

const ROOMY: u64 = 1 << 20;

fn cache_file() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp dir");
    let path = dir.path().join("cache.sqlite");
    (dir, path)
}

fn key(digest: u8) -> DocumentKey {
    DocumentKey {
        size_bytes: 1000,
        mtime_ns: 7,
        digest: vec![digest; 64],
    }
}

fn texts(count: usize) -> Vec<PageEntry> {
    (0..count)
        .map(|index| PageEntry::Text(format!("page {index} text")))
        .collect()
}

fn prime(cache: &Cache, key: &DocumentKey, form: Form, entries: &[PageEntry], page_count: usize) {
    cache.write(
        key,
        Path::new("/doc.pdf"),
        page_count,
        form,
        entries.iter().enumerate(),
    );
}

fn sql(path: &Path, statement: &str) {
    Connection::open(path)
        .expect("open")
        .execute_batch(statement)
        .expect("corrupt");
}

fn count(path: &Path, table: &str) -> i64 {
    let connection = Connection::open(path).expect("open");
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count")
}

#[test]
fn a_changed_digest_misses_even_with_the_same_size_and_time() {
    let (_dir, path) = cache_file();
    let cache = Cache::open(&path, ROOMY);
    prime(&cache, &key(1), Form::Text, &texts(3), 3);
    let hits = cache.lookup(&key(1), Form::Text, &[0, 1, 2]);
    assert_eq!(hits.get(&1), texts(3).get(1));
    assert_eq!(hits.len(), 3);
    assert_eq!(cache.document(&key(2)), None);
    assert!(cache.lookup(&key(2), Form::Text, &[0, 1, 2]).is_empty());
}

#[test]
fn a_document_its_rows_contradict_is_dropped_and_can_be_primed_again() {
    let corruptions = [
        "UPDATE documents SET page_count = 1",
        "UPDATE documents SET page_count = size_bytes + 1",
        "UPDATE pages SET page_index = 9999 WHERE form = 'text' AND page_index = 2",
    ];
    for corruption in corruptions {
        let (_dir, path) = cache_file();
        let cache = Cache::open(&path, ROOMY);
        prime(&cache, &key(1), Form::Text, &texts(3), 3);
        sql(&path, corruption);
        assert_eq!(cache.document(&key(1)), None, "{corruption}");
        assert!(
            cache.lookup(&key(1), Form::Text, &[0, 1, 2]).is_empty(),
            "{corruption}"
        );

        let sentinel = PageEntry::Text("sentinel".into());
        prime(
            &cache,
            &key(1),
            Form::Text,
            std::slice::from_ref(&sentinel),
            3,
        );
        assert_eq!(
            cache.lookup(&key(1), Form::Text, &[0]).get(&0),
            Some(&sentinel),
            "{corruption}"
        );
    }
}

#[test]
fn an_unreadable_row_is_skipped_and_the_others_served() {
    let words = PageEntry::Words(WordColumns {
        text: "alpha\nbeta".into(),
        rects: vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0],
        lines: vec![0, 0, 0, 1],
    });
    let cases = [
        (
            Form::Text,
            texts(3),
            "UPDATE pages SET text_value = x'00' WHERE page_index = 1",
        ),
        (
            Form::Count,
            vec![PageEntry::Count { chars: 5, words: 1 }; 3],
            "UPDATE pages SET char_count = -1 WHERE page_index = 1",
        ),
        (
            Form::Words,
            vec![words; 3],
            "UPDATE pages SET word_text = word_text || char(10) || 'orphanmarker' WHERE page_index = 1",
        ),
    ];
    for (form, entries, corruption) in cases {
        let (_dir, path) = cache_file();
        let cache = Cache::open(&path, ROOMY);
        prime(&cache, &key(1), form, &entries, 3);
        sql(&path, corruption);
        let hits = cache.lookup(&key(1), form, &[0, 1, 2]);
        let mut served: Vec<usize> = hits.keys().copied().collect();
        served.sort_unstable();
        assert_eq!(served, [0, 2], "{corruption}");
        assert_eq!(hits.get(&2), entries.get(2), "{corruption}");
    }
}

#[test]
fn a_zero_budget_serves_nothing_from_a_primed_file() {
    let (_dir, path) = cache_file();
    prime(
        &Cache::open(&path, ROOMY),
        &key(1),
        Form::Text,
        &texts(2),
        2,
    );
    let disabled = Cache::open(&path, 0);
    assert!(!disabled.enabled());
    assert_eq!(disabled.document(&key(1)), None);
    assert!(disabled.lookup(&key(1), Form::Text, &[0, 1]).is_empty());
}

#[test]
fn a_budget_smaller_than_one_document_stores_nothing() {
    let (_dir, path) = cache_file();
    let cache = Cache::open(&path, 1);
    prime(
        &cache,
        &key(1),
        Form::Text,
        &vec![PageEntry::Text(String::new()); 4],
        4,
    );
    assert_eq!((count(&path, "documents"), count(&path, "pages")), (0, 0));
}

#[test]
fn a_write_past_the_budget_evicts_the_older_document() {
    let (_dir, path) = cache_file();
    prime(
        &Cache::open(&path, ROOMY),
        &key(1),
        Form::Text,
        &texts(2),
        2,
    );
    let first_bytes: i64 = Connection::open(&path)
        .expect("open")
        .query_row("SELECT row_bytes FROM documents", [], |row| row.get(0))
        .expect("row bytes");
    let cap = first_bytes + (first_bytes / 2).max(1);
    let cache = Cache::open(&path, u64::try_from(cap).expect("positive"));
    prime(&cache, &key(2), Form::Text, &texts(2), 2);

    assert_eq!(cache.document(&key(1)), None);
    assert_eq!(
        cache.document(&key(2)).map(|document| document.page_count),
        Some(2)
    );
    assert_eq!(count(&path, "pages"), 2);
    let stored: i64 = Connection::open(&path)
        .expect("open")
        .query_row("SELECT sum(row_bytes) FROM documents", [], |row| row.get(0))
        .expect("row bytes");
    assert!(stored <= cap, "{stored} > {cap}");
}

#[test]
fn cache_enables_incremental_auto_vacuum_and_last_used_index() {
    let (_dir, path) = cache_file();
    let cache = Cache::open(&path, ROOMY);
    assert!(cache.enabled());
    let conn = Connection::open(&path).expect("open");
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal_mode");
    assert_eq!(mode.to_lowercase(), "wal");
    let auto_vacuum: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .expect("auto_vacuum");
    assert_eq!(auto_vacuum, 2, "expected INCREMENTAL auto_vacuum (2)");
    let has_idx: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_documents_last_used'",
            [],
            |row| row.get(0),
        )
        .expect("index check");
    assert_eq!(has_idx, 1);
}

#[test]
fn f32_zstd_compact_cache_roundtrips_and_migrates_legacy_rows() {
    let (_dir, path) = cache_file();
    let cache = Cache::open(&path, 8 * ROOMY);

    // 400 words with realistic PDF coordinates and line/block IDs.
    let word_count = 400usize;
    let text = (0..word_count)
        .map(|i| format!("token_{i:04}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut rects = Vec::with_capacity(word_count * 4);
    let mut lines = Vec::with_capacity(word_count * 2);
    for i in 0..word_count {
        let x = (i % 10) as f64 * 50.0 + 36.0;
        let y = (i / 10) as f64 * 14.0 + 72.0;
        rects.extend_from_slice(&[x, y, x + 42.5, y + 11.25]);
        lines.extend_from_slice(&[(i / 40) as i32, (i / 10) as i32]);
    }
    let expected = PageEntry::Words(WordColumns {
        text: text.clone(),
        rects: rects.clone(),
        lines: lines.clone(),
    });
    prime(
        &cache,
        &key(9),
        Form::Words,
        std::slice::from_ref(&expected),
        1,
    );

    let hits = cache.lookup(&key(9), Form::Words, &[0]);
    assert_eq!(hits.get(&0), Some(&expected));

    // Verify compressed size is far smaller than raw f64 rects (400*4*8 = 12,800 B) + lines + text.
    let raw_bytes = text.len() + rects.len() * 8 + lines.len() * 4;
    let stored_bytes: i64 = Connection::open(&path)
        .expect("open")
        .query_row("SELECT row_bytes FROM pages WHERE page_index = 0", [], |r| {
            r.get(0)
        })
        .expect("row_bytes");
    assert!(
        (stored_bytes as usize) * 3 < raw_bytes,
        "expected >3x compression: stored={stored_bytes} raw={raw_bytes}"
    );

    // Inject a legacy uncompressed f64/i32 row directly and verify backward-compatible decode + migration.
    let legacy_rects: Vec<u8> = rects.iter().flat_map(|v| v.to_ne_bytes()).collect();
    let legacy_lines: Vec<u8> = lines.iter().flat_map(|v| v.to_ne_bytes()).collect();
    {
        let conn = Connection::open(&path).expect("open");
        conn.execute(
            "UPDATE pages SET word_text=?, rects=?, lines=?, row_bytes=? WHERE page_index = 0",
            rusqlite::params![&text, &legacy_rects, &legacy_lines, raw_bytes as i64],
        )
        .expect("inject legacy");
    }
    assert_eq!(cache.lookup(&key(9), Form::Words, &[0]).get(&0), Some(&expected));

    let migrated = cache.compact_legacy().expect("compact_legacy");
    assert_eq!(migrated, 1);
    assert_eq!(cache.lookup(&key(9), Form::Words, &[0]).get(&0), Some(&expected));
    let after_bytes: i64 = Connection::open(&path)
        .expect("open")
        .query_row("SELECT row_bytes FROM pages WHERE page_index = 0", [], |r| {
            r.get(0)
        })
        .expect("row_bytes");
    assert!((after_bytes as usize) * 3 < raw_bytes);
}
