use std::fmt::Write as _;
use std::io::Write as _;

use preci_core::config::CheckKind;
use preci_digest::fallback::fallback_failures;

fn write_log(dir: &tempfile::TempDir, name: &str, body: &[u8]) -> std::path::PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn binary_log_fallback() {
    // 50 MB of noise (about 25 bytes a line) with one error line in the middle.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.log");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let noise = b"noise line 0123456789 ok\n";
    let lines = 50 * 1024 * 1024 / noise.len();
    for i in 0..lines {
        if i == lines / 2 {
            f.write_all(b"ERROR: boom\n").unwrap();
        }
        f.write_all(noise).unwrap();
    }
    // A run of raw non-UTF-8 bytes must not break extraction either.
    f.write_all(&[0xff, 0xfe, 0x00, b'\n']).unwrap();
    f.flush().unwrap();
    drop(f);

    let out = fallback_failures("test", CheckKind::Test, &path);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(out[0].message.contains("boom"), "{}", out[0].message);
    let (first, last) = out[0].log_lines.unwrap();
    assert_eq!(first, (lines / 2) as u64 + 1 - 3);
    assert!(last >= first + 8);
}

#[test]
fn windows_are_three_before_eight_after_plus_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::new();
    for i in 1..=100 {
        if i == 40 {
            body.push_str("FAILED thing at src/lib.rs:7\n");
        } else {
            writeln!(body, "line {i}").unwrap();
        }
    }
    let path = write_log(&dir, "a.log", body.as_bytes());
    let out = fallback_failures("build", CheckKind::Build, &path);
    assert_eq!(out.len(), 1);
    let f = &out[0];
    assert_eq!(f.log_lines, Some((37, 48)));
    assert_eq!(f.file.as_deref(), Some("src/lib.rs"));
    assert_eq!(f.line, Some(7));
    let detail = f.detail.as_deref().unwrap();
    assert!(detail.contains("line 37"));
    assert!(detail.contains("line 48"));
    assert!(!detail.contains("line 36"));
    // The last 20 lines come along as the tail.
    assert!(detail.contains("line 81") && detail.contains("line 100"));
    assert!(!detail.contains("line 80\n"));
}

#[test]
fn only_the_last_five_error_lines_count() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::new();
    for i in 1..=7 {
        for j in 0..30 {
            writeln!(body, "pad {i}-{j}").unwrap();
        }
        writeln!(body, "error number {i}").unwrap();
    }
    let path = write_log(&dir, "b.log", body.as_bytes());
    let out = fallback_failures("lint", CheckKind::Lint, &path);
    assert_eq!(out.len(), 5);
    assert!(out[0].message.contains("error number 3"));
    assert!(out[4].message.contains("error number 7"));
}

#[test]
fn identical_windows_are_deduplicated() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::new();
    for _ in 0..2 {
        for j in 0..20 {
            writeln!(body, "filler {j}").unwrap();
        }
        body.push_str("error: same\n");
        for j in 0..20 {
            writeln!(body, "after {j}").unwrap();
        }
    }
    let path = write_log(&dir, "c.log", body.as_bytes());
    let out = fallback_failures("t", CheckKind::Test, &path);
    // The two windows differ only in where they sit, so they have identical text.
    assert_eq!(out.len(), 1, "{out:?}");
}

#[test]
fn no_error_lines_yields_the_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::new();
    for i in 1..=50 {
        writeln!(body, "step {i}").unwrap();
    }
    let path = write_log(&dir, "d.log", body.as_bytes());
    let out = fallback_failures("t", CheckKind::Other, &path);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].message, "step 50");
    assert_eq!(out[0].log_lines, Some((31, 50)));
}

#[test]
fn empty_or_missing_log_yields_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_log(&dir, "e.log", b"");
    assert!(fallback_failures("t", CheckKind::Test, &path).is_empty());
    assert!(fallback_failures("t", CheckKind::Test, &dir.path().join("nope.log")).is_empty());
}

#[test]
fn crlf_logs_are_clean() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::new();
    for i in 1..=30 {
        if i == 15 {
            body.push_str("ERROR: boom\r\n");
        } else {
            write!(body, "line {i}\r\n").unwrap();
        }
    }
    let path = write_log(&dir, "crlf.log", body.as_bytes());
    let out = fallback_failures("t", CheckKind::Test, &path);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].message, "ERROR: boom");
    assert_eq!(out[0].log_lines, Some((12, 23)));
    assert!(!out[0].detail.as_deref().unwrap().contains('\r'));
}

#[test]
fn ansi_colors_and_progress_overwrites_are_stripped() {
    let dir = tempfile::tempdir().unwrap();
    let body = "start\n\
        Downloading 10%\rDownloading 60%\rDownloading 100%\n\
        \x1b[1m\x1b[31merror\x1b[0m[E0308]: mismatched types at src/main.rs:9\n\
        \x1b]8;;http://x\x07link\x1b]8;;\x07 done\n";
    let path = write_log(&dir, "ansi.log", body.as_bytes());
    let out = fallback_failures("build", CheckKind::Build, &path);
    assert_eq!(out.len(), 1);
    assert_eq!(
        out[0].message,
        "error[E0308]: mismatched types at src/main.rs:9"
    );
    assert_eq!(out[0].file.as_deref(), Some("src/main.rs"));
    let detail = out[0].detail.as_deref().unwrap();
    assert!(!detail.contains('\x1b'), "{detail:?}");
    assert!(detail.contains("Downloading 100%"));
    assert!(!detail.contains("Downloading 10%"));
    assert!(detail.contains("link done"));
}

/// Lines of 50 bytes (the last one 51..=100) with no error words, `n` bytes in total.
fn filler(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while n > 100 {
        out.extend(std::iter::repeat_n(b'a', 49));
        out.push(b'\n');
        n -= 50;
    }
    out.extend(std::iter::repeat_n(b'a', n - 1));
    out.push(b'\n');
    out
}

#[test]
fn error_line_straddling_a_chunk_boundary() {
    const CHUNK: usize = 1 << 20;
    let err = b"error: split-boom at src/lib.rs:3\n";
    let prefix = filler(2 * CHUNK + 1000);
    // The scan reads size - CHUNK onwards first; start the error line 5 bytes before that.
    let tail_len = CHUNK + 5 - err.len();
    let mut body = prefix.clone();
    body.extend_from_slice(err);
    body.extend(filler(tail_len));
    let boundary = body.len() - CHUNK;
    assert_eq!(boundary, prefix.len() + 5, "test setup");

    let dir = tempfile::tempdir().unwrap();
    let path = write_log(&dir, "straddle.log", &body);
    let out = fallback_failures("t", CheckKind::Test, &path);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].message, "error: split-boom at src/lib.rs:3");
    let err_line = prefix.iter().filter(|&&b| b == b'\n').count() as u64 + 1;
    assert_eq!(out[0].log_lines.unwrap().0, err_line - 3);
    assert_eq!(out[0].line, Some(3));
}

#[test]
fn a_word_inside_a_name_with_underscores_is_no_failure() {
    let dir = tempfile::tempdir().unwrap();
    let body = "  CACHE_ON_FAILURE: false\nbuilding\nlib.py:3: value was wrong\n\
                AssertionError\nmy_error_count=0\n";
    let path = write_log(&dir, "n.log", body.as_bytes());
    let out = fallback_failures("lint", CheckKind::Lint, &path);
    let messages: Vec<&str> = out.iter().map(|f| f.message.as_str()).collect();
    assert_eq!(messages, ["AssertionError"]);

    // The word on its own still counts, also with underscores around it.
    for line in ["FAILURE: 1 of 3", "__error__ raised", "(failed) a_b"] {
        let path = write_log(&dir, "w.log", format!("{line}\nbye\n").as_bytes());
        let out = fallback_failures("lint", CheckKind::Lint, &path);
        assert_eq!(out[0].message, line);
    }

    // With nothing but such a name, the tail is still a failure.
    let path = write_log(&dir, "o.log", b"  CACHE_ON_FAILURE: false\nbye\n");
    let out = fallback_failures("lint", CheckKind::Lint, &path);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].message, "bye");
}
