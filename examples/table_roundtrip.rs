//! Synthetic encrypted-storage table round-trip acceptance.
//!
//! Writes synthetic TSV bytes through `History`, closes and reopens the
//! encrypted database, and compares every stored byte with a bounded buffer.
//! This measures storage, not AppKit or Excel/Numbers interoperability.
//!
//! Pass a scratch directory and optionally `full` to include 40x3000,
//! 60x10000 and 60x50000 samples after the small sample. The fixed key is only
//! for these disposable synthetic databases, never user history.

use clipmini::{
    constants, model::UTI_UTF8_PLAIN_TEXT, Capture, EntryKind, History, Representation, Retention,
    SaveMode,
};
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

// Temporary acceptance-only key; never a user key.
const ACCEPTANCE_KEY: [u8; 32] = [0x73; 32];

/// Writes a tab-separated table with the text shapes a spreadsheet copy can
/// contain: Chinese, Emoji, an empty cell, quoted cells, an embedded newline,
/// an embedded tab, escaped quotes, a formula-like value, CRLF row endings, and
/// many ordinary mixed columns.
fn write_fixture(path: &Path, columns: usize, rows: usize) -> Result<(), Box<dyn Error>> {
    let mut out = BufWriter::new(File::create(path)?);
    for row in 1..=rows {
        for column in 0..columns {
            if column != 0 {
                out.write_all(b"\t")?;
            }
            match column {
                0 => write!(out, "{row}")?,
                1 => write!(out, "记录{row}")?,
                2 => write!(out, "😀{row}")?,
                3 => (),
                4 => out.write_all(b"\"line one\nline two\"")?,
                5 => out.write_all(b"\"tab\tinside\"")?,
                6 => out.write_all(b"\"a\"\"b\"")?,
                7 => out.write_all(b"=1+2")?,
                _ => write!(out, "{row}:{column}:值")?,
            }
        }
        out.write_all(b"\r\n")?;
    }
    out.flush()?;
    Ok(())
}

/// Compares the loaded body against the fixture with one bounded read buffer;
/// the fixture is never materialized a second time.
fn verify_exact(path: &Path, actual: &[u8]) -> Result<(), Box<dyn Error>> {
    let expected_len = usize::try_from(fs::metadata(path)?.len())?;
    if actual.len() != expected_len {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "replayed length {} differs from fixture {}",
                actual.len(),
                expected_len
            ),
        )
        .into());
    }

    let mut expected = BufReader::new(File::open(path)?);
    let mut chunk = [0u8; 64 * 1024];
    let mut offset = 0;
    loop {
        let count = expected.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        let end = offset + count;
        assert_eq!(
            &actual[offset..end],
            &chunk[..count],
            "full-byte replay differs at offset {offset}"
        );
        offset = end;
    }
    assert_eq!(offset, actual.len());
    Ok(())
}

/// Scans one SQLite file for a distinctive fixture marker using a bounded
/// window. A match means plaintext content reached the database.
fn contains_marker(path: &Path, marker: &[u8]) -> Result<bool, Box<dyn Error>> {
    if !path.exists() {
        return Ok(false);
    }
    let mut file = BufReader::new(File::open(path)?);
    let mut chunk = [0u8; 64 * 1024];
    let mut carry = Vec::with_capacity(marker.len().saturating_sub(1));
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        let mut window = Vec::with_capacity(carry.len() + count);
        window.extend_from_slice(&carry);
        window.extend_from_slice(&chunk[..count]);
        if window
            .windows(marker.len())
            .any(|candidate| candidate == marker)
        {
            return Ok(true);
        }
        let keep = marker.len().saturating_sub(1).min(window.len());
        carry.clear();
        carry.extend_from_slice(&window[window.len() - keep..]);
    }
    Ok(false)
}

fn run_case(root: &Path, phase: &str, columns: usize, rows: usize) -> Result<(), Box<dyn Error>> {
    let case = root.join(format!("{columns}x{rows}"));
    fs::create_dir(&case)?;

    let fixture = case.join("fixture.tsv");
    write_fixture(&fixture, columns, rows)?;
    let body = fs::read(&fixture)?;
    let bytes = body.len();
    assert!(bytes <= constants::MAX_TEXT_CAPTURE_BYTES as usize);

    let db_path = case.join("history.db");
    let history = History::open(&db_path, ACCEPTANCE_KEY)?;
    let epoch = AtomicU64::new(0);
    let start = Instant::now();
    let id = history
        .save(
            Capture {
                created_at: clipmini::now_millis(),
                source_app: Some("Clipmini.Acceptance.SyntheticTable".to_owned()),
                mode: SaveMode::TableText,
                representations: vec![Representation {
                    uti: UTI_UTF8_PLAIN_TEXT.to_owned(),
                    data: body,
                }],
            },
            &Retention::default(),
            0,
            &epoch,
        )?
        .expect("a valid synthetic sample must be retained");
    let save_ms = start.elapsed().as_secs_f64() * 1000.0;

    let start = Instant::now();
    let summaries = history.summaries(9, 0)?;
    let summary_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, id);
    assert_eq!(summaries[0].mode, SaveMode::TableText);
    assert_eq!(summaries[0].kind, EntryKind::Text);
    assert!(summaries[0].has_text);
    assert!(!summaries[0].summary.is_empty());
    assert!(summaries[0].summary.chars().count() <= constants::SUMMARY_MAX_CHARS);
    assert_eq!(
        summaries[0].size_bytes,
        (bytes + summaries[0].summary.len()) as u64
    );

    // Close the writer, then verify the saved database holds no plaintext
    // prefix before reopening it. This is a bounded marker observation, not a
    // substitute for the Core encryption tests.
    drop(history);
    let marker = "1\t记录1\t😀1".as_bytes();
    let wal_path = case.join("history.db-wal");
    let plaintext_absent =
        !contains_marker(&db_path, marker)? && !contains_marker(&wal_path, marker)?;
    assert!(
        plaintext_absent,
        "plaintext fixture marker found in the database"
    );
    let wal_present = wal_path.exists();

    let start = Instant::now();
    let history = History::open(&db_path, ACCEPTANCE_KEY)?;
    let reopen_ms = start.elapsed().as_secs_f64() * 1000.0;

    let start = Instant::now();
    let capture = history.load(id)?.expect("saved history survives reopen");
    let replay_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(capture.mode, SaveMode::TableText);
    assert_eq!(capture.representations.len(), 1);
    assert_eq!(capture.representations[0].uti, UTI_UTF8_PLAIN_TEXT);
    verify_exact(&fixture, &capture.representations[0].data)?;
    drop(history);

    let summary_chars = summaries[0].summary.chars().count();
    let summary_bytes = summaries[0].summary.len();
    println!(
        "{{\"scope\":\"synthetic_core_roundtrip\",\"phase\":\"{phase}\",\"columns\":{columns},\
         \"rows\":{rows},\"bytes\":{bytes},\"save_ms\":{save_ms:.3},\
         \"summary_ms\":{summary_ms:.3},\"summary_chars\":{summary_chars},\
         \"summary_bytes\":{summary_bytes},\"reopen_ms\":{reopen_ms:.3},\
         \"replay_ms\":{replay_ms:.3},\"full_bytes_equal\":true,\
         \"plaintext_marker_absent\":{plaintext_absent},\"wal_present\":{wal_present}}}",
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let root = args
        .next()
        .expect("temporary acceptance directory required");
    if args.next().as_deref() == Some("full") {
        fs::create_dir_all(&root)?;
        run_case(Path::new(&root), "micro", 12, 80)?;
        for (columns, rows) in [(40, 3_000), (60, 10_000), (60, 50_000)] {
            run_case(Path::new(&root), "full", columns, rows)?;
        }
    } else {
        fs::create_dir_all(&root)?;
        run_case(Path::new(&root), "micro", 12, 80)?;
    }
    Ok(())
}
