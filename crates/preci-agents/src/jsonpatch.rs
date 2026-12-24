//! Insert, replace and remove values in JSON files by changing only the bytes of those values.
//!
//! serde_json decides whether a file is valid and what it holds; a small scanner ([`scan`]) then
//! says where each value sits in the text, so everything preci does not own keeps its formatting.
//! New text follows the file's indent and line endings.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::owned::{FlatHook, HookId, same_program};
use crate::{Error, Result};

const BOM: &[u8] = b"\xEF\xBB\xBF";

struct Format {
    /// `None` means compact, single-line output.
    indent: Option<Vec<u8>>,
    crlf: bool,
    bom: bool,
}

impl Format {
    fn detect(text: &str, bom: bool) -> Format {
        let crlf = text.contains("\r\n");
        let indent = if text.trim().is_empty() {
            Some(b"  ".to_vec())
        } else if !text.trim_end().contains('\n') {
            None
        } else {
            text.lines()
                .skip(1)
                .find_map(|line| {
                    let ws: String = line
                        .chars()
                        .take_while(|c| *c == ' ' || *c == '\t')
                        .collect();
                    (!ws.is_empty() && ws.len() < line.len()).then(|| ws.into_bytes())
                })
                .or_else(|| Some(b"  ".to_vec()))
        };
        Format { indent, crlf, bom }
    }
}

/// A JSON file split into what the edits need.
struct Doc {
    text: String,
    root: Value,
    fmt: Format,
}

/// The document in `bytes`. A missing or blank file is an empty object, written like most agent
/// settings files: two-space indent and a final newline.
fn parse(path: &Path, bytes: Option<&[u8]>) -> Result<Doc> {
    let invalid = |detail: String| Error::InvalidFile {
        path: path.to_path_buf(),
        what: "JSON".into(),
        detail,
    };
    let bytes = bytes.unwrap_or(b"\n");
    let (bom, body) = match bytes.strip_prefix(BOM) {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    let text = std::str::from_utf8(body).map_err(|_| invalid("it is not valid UTF-8".into()))?;
    let fmt = Format::detect(text, bom);
    let text = if text.trim().is_empty() {
        format!("{{}}{text}")
    } else {
        text.to_string()
    };
    let root = serde_json::from_str(&text).map_err(|e| invalid(e.to_string()))?;
    Ok(Doc { text, root, fmt })
}

/// The value in `bytes`, when it is valid JSON (a BOM is fine).
pub(crate) fn read_value(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes.strip_prefix(BOM).unwrap_or(bytes)).ok()
}

impl Doc {
    fn into_bytes(self) -> Vec<u8> {
        let mut out = if self.fmt.bom { BOM.to_vec() } else { vec![] };
        out.extend(self.text.into_bytes());
        out
    }

    /// Replace the bytes `from..to` and read the document again.
    fn splice(mut self, path: &Path, from: usize, to: usize, with: &str) -> Result<Doc> {
        self.text.replace_range(from..to, with);
        self.root = serde_json::from_str(&self.text).map_err(|e| {
            Error::Other(format!(
                "preci could not edit {} safely ({e}), so it left the file unchanged. This is a preci bug; run `preci doctor` and report it.",
                path.display()
            ))
        })?;
        Ok(self)
    }

    /// The white space the line holding byte `at` starts with.
    fn line_indent(&self, at: usize) -> &str {
        let start = self.text[..at].rfind('\n').map_or(0, |i| i + 1);
        let line = &self.text[start..at];
        &line[..line.len() - line.trim_start().len()]
    }

    fn newline(&self) -> &'static str {
        if self.fmt.crlf { "\r\n" } else { "\n" }
    }

    /// `value` as text: spread over lines that continue at `indent`, or on one line for `None`.
    fn render(&self, value: &Value, indent: Option<&str>) -> String {
        match (indent, &self.fmt.indent) {
            (Some(indent), Some(unit)) => {
                let mut buf = Vec::new();
                let fmt = serde_json::ser::PrettyFormatter::with_indent(unit);
                let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
                if value.serialize(&mut ser).is_err() {
                    return value.to_string();
                }
                String::from_utf8_lossy(&buf).replace('\n', &format!("{}{indent}", self.newline()))
            }
            _ => value.to_string(),
        }
    }

    /// Add an item (an array element, or an object entry when there is a `key`) at the end of
    /// the container `node`.
    fn push(self, path: &Path, node: &Node, key: Option<&str>, value: &Value) -> Result<Doc> {
        let pretty = self.fmt.indent.is_some();
        let name = key.map_or_else(String::new, |k| {
            format!("{}{}", Value::from(k), if pretty { ": " } else { ":" })
        });
        let Some(last) = node.items.last() else {
            let with = match &self.fmt.indent {
                Some(unit) => {
                    let outer = self.line_indent(node.start).to_string();
                    let inner = format!("{outer}{}", String::from_utf8_lossy(unit));
                    let nl = self.newline();
                    let text = self.render(value, Some(&inner));
                    format!("{nl}{inner}{name}{text}{nl}{outer}")
                }
                None => format!("{name}{value}"),
            };
            return self.splice(path, node.start + 1, node.end - 1, &with);
        };
        let end = last.node.end;
        // Items on lines of their own get another line; items on one line stay on it.
        let spread = self.text[node.start..node.items[0].start].contains('\n');
        let with = if spread {
            let indent = self.line_indent(last.start).to_string();
            let text = self.render(value, Some(&indent));
            format!(",{}{indent}{name}{text}", self.newline())
        } else {
            format!("{}{name}{value}", if pretty { ", " } else { "," })
        };
        self.splice(path, end, end, &with)
    }

    /// Put `value` in the place of the item that starts at `start` and whose value is `node`.
    fn replace(self, path: &Path, node: &Node, value: &Value) -> Result<Doc> {
        let spread = self.text[node.start..node.end].contains('\n');
        let indent = self.line_indent(node.start).to_string();
        let text = self.render(value, spread.then_some(indent.as_str()));
        self.splice(path, node.start, node.end, &text)
    }

    /// Take out the item at `at` (indexes from the root), and every container that this leaves
    /// empty, except the root.
    fn cut(self, path: &Path, at: &[usize]) -> Result<Doc> {
        let root = scan(&self.text);
        let mut chain = vec![&root];
        for i in &at[..at.len() - 1] {
            chain.push(&chain[chain.len() - 1].items[*i].node);
        }
        let mut depth = at.len() - 1;
        while depth > 0 && chain[depth].items.len() == 1 {
            depth -= 1;
        }
        let (node, i) = (chain[depth], at[depth]);
        let (from, to) = if node.items.len() == 1 {
            (node.start + 1, node.end - 1)
        } else if i > 0 {
            (node.items[i - 1].node.end, node.items[i].node.end)
        } else {
            (node.items[0].start, node.items[1].start)
        };
        self.splice(path, from, to, "")
    }
}

/// Where a value sits in the text.
struct Node {
    start: usize,
    end: usize,
    items: Vec<Item>,
}

struct Item {
    /// Where the item starts: at its key, in an object.
    start: usize,
    key: Option<String>,
    node: Node,
}

/// The positions of every value in `text`, which must be valid JSON.
fn scan(text: &str) -> Node {
    Scanner {
        b: text.as_bytes(),
        i: 0,
    }
    .value()
}

struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> u8 {
        self.b.get(self.i).copied().unwrap_or(b']')
    }

    fn space(&mut self) {
        while self.b.get(self.i).is_some_and(u8::is_ascii_whitespace) {
            self.i += 1;
        }
    }

    fn string(&mut self) {
        self.i += 1;
        while self.i < self.b.len() && self.b[self.i] != b'"' {
            self.i += if self.b[self.i] == b'\\' { 2 } else { 1 };
        }
        self.i += 1;
    }

    fn value(&mut self) -> Node {
        self.space();
        let start = self.i;
        let mut items = Vec::new();
        match self.peek() {
            b'"' => self.string(),
            open @ (b'{' | b'[') => {
                self.i += 1;
                self.space();
                while !matches!(self.peek(), b'}' | b']') {
                    let at = self.i;
                    let mut key = None;
                    if open == b'{' {
                        self.string();
                        key = serde_json::from_slice(&self.b[at..self.i]).ok();
                        self.space();
                        self.i += 1; // the colon
                    }
                    let node = self.value();
                    items.push(Item {
                        start: at,
                        key,
                        node,
                    });
                    self.space();
                    if self.peek() == b',' {
                        self.i += 1;
                        self.space();
                    }
                }
                self.i += 1;
            }
            _ => {
                while self
                    .b
                    .get(self.i)
                    .is_some_and(|c| !c.is_ascii_whitespace() && !matches!(c, b',' | b'}' | b']'))
                {
                    self.i += 1;
                }
            }
        }
        Node {
            start,
            end: self.i,
            items,
        }
    }
}

/// The index of the item `token` names in the container `value`, whose positions are `node`.
fn index_of(value: &Value, node: &Node, token: &str) -> Option<usize> {
    match value {
        // Of two equal keys the last one counts, as for every JSON reader.
        Value::Object(_) => node
            .items
            .iter()
            .rposition(|i| i.key.as_deref() == Some(token)),
        Value::Array(a) => token.parse().ok().filter(|i| *i < a.len()),
        _ => None,
    }
}

/// Follow `toks` from the root as far as they exist: the indexes taken.
fn walk(doc: &Doc, toks: &[String]) -> Vec<usize> {
    let root = scan(&doc.text);
    let (mut value, mut node, mut at) = (&doc.root, &root, Vec::new());
    for tok in toks {
        let Some(i) = index_of(value, node, tok) else {
            break;
        };
        let next = match value {
            Value::Object(m) => m.get(tok),
            Value::Array(a) => a.get(i),
            _ => None,
        };
        let Some(next) = next else { break };
        at.push(i);
        (value, node) = (next, &node.items[i].node);
    }
    at
}

fn node_at<'a>(root: &'a Node, at: &[usize]) -> &'a Node {
    at.iter().fold(root, |n, i| &n.items[*i].node)
}

fn value_at<'a>(root: &'a Value, toks: &[String]) -> Option<&'a Value> {
    toks.iter().try_fold(root, |v, tok| match v {
        Value::Object(m) => m.get(tok),
        Value::Array(a) => a.get(tok.parse::<usize>().ok()?),
        _ => None,
    })
}

fn tokens(pointer: &str) -> Result<Vec<String>> {
    let rest = pointer
        .strip_prefix('/')
        .ok_or_else(|| Error::Other(format!(
            "preci planned the JSON pointer `{pointer}`, which does not start with `/`. This is a preci bug; run `preci doctor` and report it."
        )))?;
    Ok(rest
        .split('/')
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect())
}

fn is_index(token: &str) -> bool {
    token == "-" || token.parse::<usize>().is_ok()
}

fn conflict(path: &Path, pointer: &str) -> Error {
    Error::InvalidFile {
        path: path.to_path_buf(),
        what: "JSON".into(),
        detail: format!("the value at `{pointer}` has a different shape than preci expects"),
    }
}

/// Insert `value` at `pointer`, creating missing objects and arrays on the way.
pub(crate) fn insert(
    path: &Path,
    bytes: Option<&[u8]>,
    pointer: &str,
    value: &Value,
) -> Result<Vec<u8>> {
    let doc = parse(path, bytes)?;
    Ok(insert_doc(path, doc, pointer, value)?.into_bytes())
}

fn insert_doc(path: &Path, doc: Doc, pointer: &str, value: &Value) -> Result<Doc> {
    let toks = tokens(pointer)?;
    let at = walk(&doc, &toks);
    let root = scan(&doc.text);
    if at.len() == toks.len() {
        let parent = value_at(&doc.root, &toks[..toks.len() - 1]);
        if !matches!(parent, Some(Value::Array(_))) {
            return doc.replace(path, node_at(&root, &at), value);
        }
        // An index that is taken: the new element goes before it.
        let next = &node_at(&root, &at[..at.len() - 1]).items[at[at.len() - 1]];
        let sep = if doc.fmt.indent.is_some() { ", " } else { "," };
        return doc.splice(path, next.start, next.start, &format!("{value}{sep}"));
    }
    // What is missing below the deepest container that exists.
    let (first, rest) = toks[at.len()..]
        .split_first()
        .expect("one token is missing");
    let fresh = rest.iter().rev().fold(value.clone(), |inner, tok| {
        if is_index(tok) {
            Value::Array(vec![inner])
        } else {
            Value::Object([(tok.clone(), inner)].into_iter().collect())
        }
    });
    let node = node_at(&root, &at);
    match value_at(&doc.root, &toks[..at.len()]) {
        Some(Value::Object(_)) => doc.push(path, node, Some(first), &fresh),
        Some(Value::Array(_)) if is_index(first) && rest.is_empty() => {
            doc.push(path, node, None, &fresh)
        }
        _ => Err(conflict(path, pointer)),
    }
}

/// Remove what `insert` added: the key at `pointer`, or the array element equal to `value`.
/// Containers left empty by the removal are removed too. Returns `None` when nothing matched.
pub(crate) fn remove(
    path: &Path,
    bytes: &[u8],
    pointer: &str,
    value: &Value,
) -> Result<Option<Vec<u8>>> {
    let doc = parse(path, Some(bytes))?;
    let toks = tokens(pointer)?;
    let parents = &toks[..toks.len() - 1];
    let mut at = walk(&doc, parents);
    if at.len() < parents.len() {
        return Ok(None);
    }
    let found = match value_at(&doc.root, parents) {
        Some(Value::Array(a)) => a.iter().position(|e| e == value),
        Some(v) => index_of(v, node_at(&scan(&doc.text), &at), &toks[toks.len() - 1]),
        None => None,
    };
    let Some(i) = found else { return Ok(None) };
    at.push(i);
    Ok(Some(doc.cut(path, &at)?.into_bytes()))
}

// ---------------------------------------------------------------------------------------------
// preci's own hook entries

/// The event array `pointer` appends to (`/hooks/Stop/-` gives the tokens of `/hooks/Stop`).
fn event(pointer: &str) -> Result<Vec<String>> {
    let mut toks = tokens(pointer)?;
    toks.pop();
    Ok(toks)
}

/// Where the handlers `hook` recognises are in `groups`: (group, handler, whether the group
/// holds nothing else).
fn own_handlers(groups: Option<&Value>, hook: &HookId) -> Vec<(usize, usize, bool)> {
    let mut found = Vec::new();
    for (g, group) in groups
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let handlers = group.get("hooks").and_then(Value::as_array);
        let count = handlers.map_or(0, Vec::len);
        for (h, handler) in handlers.into_iter().flatten().enumerate() {
            if hook.program_in(handler).is_some() {
                found.push((g, h, count == 1));
            }
        }
    }
    found
}

/// The program each of preci's own handlers for this event starts.
pub(crate) fn hook_programs(root: &Value, pointer: &str, hook: &HookId) -> Vec<String> {
    let Ok(toks) = event(pointer) else {
        return vec![];
    };
    let groups = value_at(root, &toks);
    own_handlers(groups, hook)
        .into_iter()
        .filter_map(|(g, h, _)| hook.program_in(&groups?[g]["hooks"][h]))
        .collect()
}

/// Make sure exactly one of preci's hook entries for this event is there. One that is there
/// already stays where it is: it becomes `value` when it is still what preci `recorded`, and
/// otherwise only the program it starts is brought up to date, so the user's own changes to it
/// (a timeout, say) are kept.
pub(crate) fn place_hook(
    path: &Path,
    bytes: Option<&[u8]>,
    pointer: &str,
    value: &Value,
    hook: &HookId,
    recorded: Option<&Value>,
) -> Result<Vec<u8>> {
    let mut doc = parse(path, bytes)?;
    let toks = event(pointer)?;
    let own = own_handlers(value_at(&doc.root, &toks), hook);
    let Some((&(g, h, _), extra)) = own.split_first() else {
        return Ok(insert_doc(path, doc, pointer, value)?.into_bytes());
    };
    // From the back, so the positions of the ones still to do stay right.
    for &(g, h, alone) in extra.iter().rev() {
        doc = cut_handler(path, doc, &toks, g, h, alone)?;
    }
    let group = &value_at(&doc.root, &toks).expect("the event is there")[g];
    if group == value {
        return Ok(doc.into_bytes());
    }
    let mut at = walk(&doc, &toks);
    at.push(g);
    if recorded == Some(group) {
        let root = scan(&doc.text);
        return Ok(doc.replace(path, node_at(&root, &at), value)?.into_bytes());
    }
    let new = &value["hooks"][0];
    let stale = !hook
        .program_in(&group["hooks"][h])
        .is_some_and(|p| same_program(&p, &hook.program));
    if stale {
        for key in ["command", "commandWindows"] {
            let mut to = toks.clone();
            to.extend([g.to_string(), "hooks".into(), h.to_string(), key.into()]);
            if value_at(&doc.root, &to).is_some() && !new[key].is_null() {
                let at = walk(&doc, &to);
                let root = scan(&doc.text);
                doc = doc.replace(path, node_at(&root, &at), &new[key])?;
            }
        }
    }
    Ok(doc.into_bytes())
}

/// Take out every hook entry of preci's for this event. `None` when there is none.
pub(crate) fn remove_hooks(
    path: &Path,
    bytes: &[u8],
    pointer: &str,
    hook: &HookId,
) -> Result<Option<Vec<u8>>> {
    let mut doc = parse(path, Some(bytes))?;
    let toks = event(pointer)?;
    let own = own_handlers(value_at(&doc.root, &toks), hook);
    if own.is_empty() {
        return Ok(None);
    }
    for (g, h, alone) in own.into_iter().rev() {
        doc = cut_handler(path, doc, &toks, g, h, alone)?;
    }
    Ok(Some(doc.into_bytes()))
}

/// Where the entries `hook` recognises are in the array of its event.
fn own_entries(entries: Option<&Value>, hook: &FlatHook) -> Vec<usize> {
    let entries = entries.and_then(Value::as_array).into_iter().flatten();
    let own = entries.enumerate();
    own.filter(|(_, e)| hook.program_in(e).is_some())
        .map(|(i, _)| i)
        .collect()
}

/// [`hook_programs`] for a [`FlatHook`].
pub(crate) fn flat_hook_programs(root: &Value, pointer: &str, hook: &FlatHook) -> Vec<String> {
    let entries = event(pointer).ok().and_then(|toks| value_at(root, &toks));
    own_entries(entries, hook)
        .into_iter()
        .filter_map(|i| hook.program_in(&entries?[i]))
        .collect()
}

/// [`place_hook`] for a [`FlatHook`].
pub(crate) fn place_flat_hook(
    path: &Path,
    bytes: Option<&[u8]>,
    pointer: &str,
    value: &Value,
    hook: &FlatHook,
    recorded: Option<&Value>,
) -> Result<Vec<u8>> {
    let mut doc = parse(path, bytes)?;
    let toks = event(pointer)?;
    let own = own_entries(value_at(&doc.root, &toks), hook);
    let Some((&first, extra)) = own.split_first() else {
        return Ok(insert_doc(path, doc, pointer, value)?.into_bytes());
    };
    for &i in extra.iter().rev() {
        doc = cut_entry(path, doc, &toks, i)?;
    }
    let entry = &value_at(&doc.root, &toks).expect("the event is there")[first];
    let mut to = toks.clone();
    to.push(first.to_string());
    let new = if recorded == Some(entry) {
        value
    } else {
        let there = hook.program_in(entry);
        if there.is_some_and(|p| same_program(&p, &hook.program)) {
            return Ok(doc.into_bytes());
        }
        to.push(hook.key.to_string());
        &value[hook.key]
    };
    let at = walk(&doc, &to);
    if value_at(&doc.root, &to) == Some(new) {
        return Ok(doc.into_bytes());
    }
    let root = scan(&doc.text);
    Ok(doc.replace(path, node_at(&root, &at), new)?.into_bytes())
}

/// [`remove_hooks`] for a [`FlatHook`].
pub(crate) fn remove_flat_hooks(
    path: &Path,
    bytes: &[u8],
    pointer: &str,
    hook: &FlatHook,
) -> Result<Option<Vec<u8>>> {
    let mut doc = parse(path, Some(bytes))?;
    let toks = event(pointer)?;
    let own = own_entries(value_at(&doc.root, &toks), hook);
    if own.is_empty() {
        return Ok(None);
    }
    for i in own.into_iter().rev() {
        doc = cut_entry(path, doc, &toks, i)?;
    }
    Ok(Some(doc.into_bytes()))
}

fn cut_entry(path: &Path, doc: Doc, event: &[String], entry: usize) -> Result<Doc> {
    let mut toks = event.to_vec();
    toks.push(entry.to_string());
    let at = walk(&doc, &toks);
    doc.cut(path, &at)
}

/// Take out one handler, or its whole group when the group holds nothing else.
fn cut_handler(
    path: &Path,
    doc: Doc,
    event: &[String],
    group: usize,
    handler: usize,
    alone: bool,
) -> Result<Doc> {
    let mut toks = event.to_vec();
    toks.push(group.to_string());
    if !alone {
        toks.extend(["hooks".to_string(), handler.to_string()]);
    }
    let at = walk(&doc, &toks);
    doc.cut(path, &at)
}

/// True when the file holds nothing but an empty JSON object (or nothing at all).
pub(crate) fn is_empty_document(bytes: &[u8]) -> bool {
    let body = bytes.strip_prefix(BOM).unwrap_or(bytes);
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    text.trim().is_empty()
        || serde_json::from_str::<Value>(text)
            .is_ok_and(|v| matches!(&v, Value::Object(m) if m.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn add(text: &str, pointer: &str, value: &Value) -> String {
        String::from_utf8(insert(Path::new("f"), Some(text.as_bytes()), pointer, value).unwrap())
            .unwrap()
    }

    fn take(text: &str, pointer: &str, value: &Value) -> String {
        let out = remove(Path::new("f"), text.as_bytes(), pointer, value).unwrap();
        String::from_utf8(out.unwrap()).unwrap()
    }

    #[test]
    fn insert_then_remove_gives_the_same_bytes_and_touches_nothing_else() {
        let value = json!({"a": [1, "x\ny"]});
        for text in [
            "{\n  \"p\": { \"q\": [1,2 ,3] },\n  \"n\": 1.0e2\n}\n",
            "{\r\n\t\"hooks\": {\r\n\t\t\"Stop\": [ {} ]\r\n\t}\r\n}",
            "{\"hooks\":{\"Pre\":[{\"m\":\"\\\"]}\"}]}}",
            "{ \"hooks\": { \"Pre\": [\n  1\n] } }",
        ] {
            let with = add(text, "/hooks/Pre/-", &value);
            let root: Value = serde_json::from_str(&with).unwrap();
            assert!(root["hooks"]["Pre"].as_array().unwrap().contains(&value));
            assert_eq!(take(&with, "/hooks/Pre/-", &value), text);
            assert_eq!(with.contains("\r\n"), text.contains("\r\n"), "{with}");
        }
    }

    #[test]
    fn a_new_file_is_indented_and_ends_in_a_newline() {
        let out = insert(Path::new("f"), None, "/a/b/-", &json!({"c": 1})).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\n  \"a\": {\n    \"b\": [\n      {\n        \"c\": 1\n      }\n    ]\n  }\n}\n"
        );
    }

    #[test]
    fn a_wrong_shape_is_refused() {
        for (text, pointer) in [
            ("{\"hooks\": 1}", "/hooks/Pre/-"),
            ("{\"hooks\": []}", "/hooks/Pre/-"),
            ("[]", "/hooks/Pre/-"),
        ] {
            let out = insert(Path::new("f"), Some(text.as_bytes()), pointer, &json!(1));
            assert!(out.is_err(), "{text}");
        }
    }

    #[test]
    fn a_value_is_replaced_in_place() {
        let text = "{\n  \"a\": { \"b\": 1 },\n  \"c\": 2\n}\n";
        assert_eq!(add(text, "/a/b", &json!(5)), text.replace('1', "5"));
    }
}
