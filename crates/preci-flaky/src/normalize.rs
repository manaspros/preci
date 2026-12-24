use std::sync::LazyLock;

use preci_core::report::Failure;
use regex::Regex;
use sha2::{Digest, Sha256};

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex is valid")
}

static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    re(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?")
});
static UUID: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b"));
static ADDR: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b0x[0-9a-f]+\b"));
// Windows absolute path: drive letter, then backslash- or slash-separated parts.
static WIN_PATH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"[A-Za-z]:[\\/](?:[^\s\\/:'"<>|]+[\\/])*([^\s\\/:'"<>|]+)"#));
// Unix absolute path, only when it starts a token so `a/b` or `1/2` are left alone.
static UNIX_PATH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(^|[\s'"(=\[])/(?:[^\s/:'"<>|]+/)*([^\s/:'"<>|]+)"#));
// Hex runs of 6+ chars that contain a digit, so plain words like "facade" survive.
static HEX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b[0-9a-f]{6,}\b"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"\d+"));

/// Strip the parts of a failure message that change between runs: timestamps,
/// UUIDs, addresses, absolute directories (the basename is kept), long hex
/// strings and numbers.
pub fn normalize(msg: &str) -> String {
    let s = TIMESTAMP.replace_all(msg, "<ts>");
    let s = UUID.replace_all(&s, "<uuid>");
    let s = ADDR.replace_all(&s, "<addr>");
    let s = WIN_PATH.replace_all(&s, "$1");
    let s = UNIX_PATH.replace_all(&s, "$1$2");
    let s = HEX.replace_all(&s, |c: &regex::Captures<'_>| {
        let m = &c[0];
        if m.bytes().any(|b| b.is_ascii_digit()) {
            "<hex>".to_string()
        } else {
            m.to_string()
        }
    });
    NUMBER.replace_all(&s, "<n>").into_owned()
}

/// Stable 16-hex-char id for a failure:
/// `sha256(test_id|kind|normalize(first line of message)|file)[..16]`.
pub fn fingerprint(f: &Failure) -> String {
    let kind = serde_json::to_value(f.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let first_line = f.message.lines().next().unwrap_or("");
    let key = format!(
        "{}|{}|{}|{}",
        f.test_id.as_deref().unwrap_or(""),
        kind,
        normalize(first_line),
        f.file.as_deref().unwrap_or("")
    );
    hex::encode(Sha256::digest(key.as_bytes()))[..16].to_string()
}
