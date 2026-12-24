//! Insert and remove values in TOML files with the `toml_edit` crate, which keeps comments,
//! ordering and whitespace of everything preci does not touch. It writes LF only, so the line
//! endings the file had are put back ([`keep_line_endings`]).

use std::path::Path;

use ::toml_edit::{DocumentMut, Item, Table};

use crate::owned::Extra;
use crate::{Error, Result};

fn parse(path: &Path, bytes: Option<&[u8]>) -> Result<DocumentMut> {
    let Some(bytes) = bytes else {
        return Ok(DocumentMut::new());
    };
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidFile {
        path: path.to_path_buf(),
        what: "TOML".into(),
        detail: "it is not valid UTF-8".into(),
    })?;
    text.parse()
        .map_err(|e: ::toml_edit::TomlError| Error::InvalidFile {
            path: path.to_path_buf(),
            what: "TOML".into(),
            detail: e.to_string(),
        })
}

fn segments(dotted: &str) -> Vec<&str> {
    dotted.split('.').collect()
}

/// Set the dotted key path `table` to `value`, creating parent tables as needed.
pub(crate) fn insert(
    path: &Path,
    bytes: Option<&[u8]>,
    table: &str,
    value: &Item,
) -> Result<Vec<u8>> {
    let mut doc = parse(path, bytes)?;
    let segs = segments(table);
    let (last, parents) = segs.split_last().expect("split always yields one segment");
    let mut cur: &mut dyn ::toml_edit::TableLike = doc.as_table_mut();
    for seg in parents {
        let mut fresh = Table::new();
        fresh.set_implicit(true);
        let item = cur.entry(seg).or_insert(Item::Table(fresh));
        cur = item.as_table_like_mut().ok_or_else(|| Error::InvalidFile {
            path: path.to_path_buf(),
            what: "TOML".into(),
            detail: format!("`{seg}` in `{table}` is not a table"),
        })?;
    }
    cur.insert(last, value.clone());
    Ok(keep_line_endings(bytes, doc.to_string()))
}

/// `new` (LF) with the line endings of `old`: lines before and after the edit keep theirs, and
/// added lines get CRLF when the file uses it.
fn keep_line_endings(old: Option<&[u8]>, new: String) -> Vec<u8> {
    let old = String::from_utf8_lossy(old.unwrap_or_default());
    if !old.contains("\r\n") {
        return new.into_bytes();
    }
    let bare = |l: &str| l.trim_end_matches('\n').trim_end_matches('\r').to_string();
    let was: Vec<&str> = old.split_inclusive('\n').collect();
    let now: Vec<&str> = new.split_inclusive('\n').collect();
    let same = |(a, b): &(&&str, &&str)| bare(a) == bare(b);
    let before = was.iter().zip(&now).take_while(same).count();
    let after = was[before..]
        .iter()
        .rev()
        .zip(now[before..].iter().rev())
        .take_while(same)
        .count();
    let mut out = was[..before].concat();
    for line in &now[before..now.len() - after] {
        out.push_str(&bare(line));
        if line.ends_with('\n') {
            out.push_str("\r\n");
        }
    }
    out.push_str(&was[was.len() - after..].concat());
    out.into_bytes()
}

/// The MCP server at `table` (a dotted path): the program it starts and its arguments. `None`
/// when there is no such table.
pub(crate) fn server_at(bytes: &[u8], table: &str) -> Option<(String, Vec<String>)> {
    let doc: DocumentMut = std::str::from_utf8(bytes).ok()?.parse().ok()?;
    let mut item = doc.as_item();
    for seg in segments(table) {
        item = item.as_table_like()?.get(seg)?;
    }
    let server = item.as_table_like()?;
    let text = |k: &str| server.get(k).and_then(Item::as_str).map(str::to_string);
    let args = server
        .get("args")
        .and_then(Item::as_array)
        .into_iter()
        .flatten()
        .map(|a| a.as_str().unwrap_or_default().to_string())
        .collect();
    Some((
        text("command").or_else(|| text("url")).unwrap_or_default(),
        args,
    ))
}

/// What the server at `table` holds besides what preci writes there (`planned`).
pub(crate) fn extra_at(bytes: &[u8], table: &str, planned: &Item) -> Option<Extra> {
    let doc: DocumentMut = std::str::from_utf8(bytes).ok()?.parse().ok()?;
    let mut item = doc.as_item();
    for seg in segments(table) {
        item = item.as_table_like()?.get(seg)?;
    }
    let text = |item: &Item| item.to_string().trim().to_string();
    let own = |key: &str, value: &Item| {
        let planned = planned.as_table_like().and_then(|t| t.get(key));
        ["command", "args"].contains(&key) || planned.is_some_and(|p| text(p) == text(value))
    };
    let names = item.as_table_like()?.iter();
    let names: Vec<&str> = names
        .filter(|(key, value)| !own(key, value))
        .map(|(key, _)| key)
        .collect();
    (!names.is_empty()).then(|| Extra {
        names: names.join(", "),
        text: format!("[{table}]\n{}\n", text(item)),
    })
}

/// Remove the key at `table`, then any parent tables left empty. `None` when it was not there.
pub(crate) fn remove(path: &Path, bytes: &[u8], table: &str) -> Result<Option<Vec<u8>>> {
    let mut doc = parse(path, Some(bytes))?;
    let segs = segments(table);
    if !remove_at(doc.as_table_mut(), &segs) {
        return Ok(None);
    }
    Ok(Some(keep_line_endings(Some(bytes), doc.to_string())))
}

fn remove_at(cur: &mut dyn ::toml_edit::TableLike, segs: &[&str]) -> bool {
    let Some((first, rest)) = segs.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return cur.remove(first).is_some();
    }
    let Some(child) = cur.get_mut(first).and_then(Item::as_table_like_mut) else {
        return false;
    };
    if !remove_at(child, rest) {
        return false;
    }
    if child.is_empty() {
        cur.remove(first);
    }
    true
}

/// True when the file holds nothing but whitespace.
pub(crate) fn is_empty_document(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|t| t.trim().is_empty())
}
