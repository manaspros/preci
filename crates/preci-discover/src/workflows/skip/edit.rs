//! The lines that preci adds to a workflow file and to `.preci.yml`, and how it takes them back.
//!
//! Every line is one that preci can write again from what is around it. So [`take_out`] removes only
//! what preci wrote: a line that somebody changed since then stays, and is named.

use super::*;

/// Ends each line that preci adds to a file, so that [`take_out`] finds it again.
const ADDED: &str = " # added by preci hosted";
/// Starts the comment that keeps a line which preci replaced.
const BEFORE: &str = "# before preci hosted: ";
/// Around a job that preci split off.
const BLOCK: (&str, &str) = (
    "# start of a job added by preci hosted",
    "# end of a job added by preci hosted",
);
const PULLS: &str = "hosted_pull_requests: skip";

/// A file with the conditions in it.
#[derive(Debug)]
pub struct Changed {
    pub text: String,
    pub plan: Plan,
    /// What has to be done by hand for the jobs that preci can't edit line by line. They keep
    /// running.
    pub refused: Vec<String>,
}

impl HostedFile {
    /// `text`, the file, with the conditions for what the checks of `config` stand in for.
    pub fn change(
        &self,
        text: &str,
        config: &Config,
        here: impl Into<Computer>,
        default: &str,
    ) -> Changed {
        let here = here.into();
        let mut fixed = BTreeMap::new();
        let mut refused = Vec::new();
        loop {
            let plan = self.plan_without(config, here, default, &fixed);
            match self.edit_all(text, &plan, default) {
                Ok(text) => {
                    return Changed {
                        text,
                        plan,
                        refused,
                    };
                }
                // Each round leaves one more job alone, so this ends.
                Err((id, why)) => {
                    refused.push(why);
                    fixed.insert(id, "preci can't add the condition to it".to_string());
                }
            }
        }
    }

    /// `text`, the file, with the conditions that `plan` asks for. `Err` when that can't be done
    /// line by line: then the line to add by hand is in it.
    pub fn edit(&self, text: &str, plan: &Plan, default: &str) -> Result<String, String> {
        self.edit_all(text, plan, default).map_err(|(_, why)| why)
    }

    fn edit_all(&self, text: &str, plan: &Plan, default: &str) -> Result<String, (String, String)> {
        let mut out = text.to_string();
        for (id, planned) in plan {
            let Some(job) = self.jobs.iter().find(|j| j.id == *id) else {
                continue;
            };
            let ours = match planned {
                Planned::Skipped { after_skipped, .. } => Some(Ours {
                    file: self.file.clone(),
                    job: id.clone(),
                    default: default.to_string(),
                    own: job.condition.clone(),
                    after: *after_skipped,
                }),
                Planned::RunsAfter => None,
                _ => continue,
            };
            // It has it already.
            if ours.is_some() && job.ours == ours {
                continue;
            }
            let condition = ours.map_or_else(|| AFTER.to_string(), |o| o.text());
            out = edit_job(&out, id, &condition).ok_or_else(|| {
                let line = ours::line(&condition);
                let what = match job.condition.is_some() || job.ours.is_some() {
                    true => "Replace the `if:` of the job by hand with this line",
                    false => "Add this line to the job by hand",
                };
                let why = format!(
                    "preci can't edit the job `{id}` in {} without changing more. {what}: {line}",
                    self.file
                );
                (id.clone(), why)
            })?;
        }
        Ok(out)
    }

    /// `text` without runs that nobody needs: one that a newer push replaced is cancelled, and a
    /// commit of a pull request isn't checked twice. Unchanged unless the file only checks and says
    /// nothing about either. `plan`: what happens to its jobs.
    pub fn tidy(&self, text: &str, default: &str, config: &Config, plan: &Plan) -> String {
        let Ok(parsed) = serde_norway::from_str::<Value>(text) else {
            return text.to_string();
        };
        // What isn't understood stays as it is.
        if self.about.keep.is_some() || self.never.is_some() || self.unknown.is_some() {
            return text.to_string();
        }
        let end = line_end(text);
        let mut out = text.to_string();
        if parsed.get("concurrency").is_none()
            && let Some(at) = start_of(&out, "jobs:")
        {
            let block = concurrency(&self.file, default).map(|line| line + end);
            out.insert_str(at, &block.concat());
        }
        // Without filters both start for the same commit, and both report the same checks. But when
        // GitHub runs pull requests in full, the run for the push is the only one it can skip.
        let only_pushes = config.hosted_pull_requests != PullRequests::Skip
            && plan
                .iter()
                .any(|(_, p)| matches!(p, Planned::Skipped { .. }));
        let events = parsed.get("on").map(|on| events_of(Some(on)));
        let events = events.unwrap_or_default();
        let free = |event: &str| {
            events
                .iter()
                .any(|(e, filter)| e == event && filter.is_none_or(Value::is_null))
        };
        if !only_pushes && free("push") && free("pull_request") {
            if let Some(at) = start_of(&out, "on: [") {
                let old = out[at..].lines().next().unwrap_or_default().to_string();
                if let Some(lines) = filtered(&old, default) {
                    let new = format!("{BEFORE}{old}{end}{}", lines.join(end));
                    out.replace_range(at..at + old.len(), &new);
                }
            } else if let Some(at) = start_of(&out, "on:")
                && let Some(push) = out[at..].find("\n  push:").map(|i| at + i + 1)
                && let Some(stop) = out[push..].find('\n').map(|i| push + i + 1)
            {
                out.insert_str(stop, &format!("{}{end}", branches(default)));
            }
        }
        match serde_norway::from_str::<Value>(&out) {
            Ok(after) if after["jobs"] == parsed["jobs"] => out,
            _ => text.to_string(),
        }
    }

    /// `text` with one leg of each matrix over systems as a job of its own, when that leg is for
    /// `here` and nothing else changes: the check keeps its name, and the other legs stay.
    pub fn split(&self, text: &str, here: Os) -> String {
        let mut out = text.to_string();
        for job in &self.jobs {
            if let Some(new) = split_job(&out, job, &self.jobs, here) {
                out = new;
            }
        }
        out
    }
}

/// `text` with `condition` as the `if:` of job `id`, and nothing else changed.
fn edit_job(text: &str, id: &str, condition: &str) -> Option<String> {
    let parsed = |t: &str| serde_norway::from_str::<Value>(t).ok();
    let mut was = parsed(text)?;
    let old = was["jobs"][id].get("if").is_some().then_some("if:");
    let out = put(text, "jobs", id, &ours::line(condition), old)?;
    let mut is = parsed(&out)?;
    let set = expression(is["jobs"][id].get("if"));
    strip_conditions(Some(&mut was));
    strip_conditions(Some(&mut is));
    (was == is && set.as_deref() == Some(condition)).then_some(out)
}

/// Only one run for a branch or a pull request goes on. On the default branch each run is alone in
/// its group: GitHub also drops runs that still wait when a newer one comes. The group has the name of
/// the file, because two workflows can have the same `name:` and would cancel each other.
fn concurrency(file: &str, default: &str) -> [String; 3] {
    let default = default.replace('\'', "''");
    [
        format!("concurrency:{ADDED}"),
        format!(
            "  group: {file}-${{{{ github.ref == 'refs/heads/{default}' && github.run_id || github.event.pull_request.number || github.ref }}}}{ADDED}"
        ),
        format!("  cancel-in-progress: true{ADDED}"),
    ]
}

fn branches(default: &str) -> String {
    format!("    branches: [{default}]{ADDED}")
}

/// `on: [push, pull_request]` with a filter for `push`.
fn filtered(on: &str, default: &str) -> Option<Vec<String>> {
    let parsed: Value = serde_norway::from_str(on).ok()?;
    let mut lines = vec![format!("on:{ADDED}")];
    for (event, _) in events_of(parsed.get("on")) {
        lines.push(format!("  {event}:{ADDED}"));
        if event == "push" {
            lines.push(branches(default));
        }
    }
    Some(lines)
}

fn split_job(text: &str, job: &HostedJob, all: &[HostedJob], here: Os) -> Option<String> {
    let parsed: Value = serde_norway::from_str(text).ok()?;
    let raw = &parsed["jobs"][job.id.as_str()];
    let matrix = raw["strategy"]["matrix"].as_mapping()?;
    let (key, legs) = matrix.iter().next().filter(|_| matrix.len() == 1)?;
    let key = key.as_str()?;
    let legs: Vec<&str> = legs
        .as_sequence()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    let leg = *legs.iter().find(|l| system_of(l) == Some(here))?;
    let used = format!("${{{{ matrix.{key} }}}}");
    let new_id = format!("{}-{}", job.id, leg.replace('.', "-"));
    let waited = all.iter().any(|j| j.needs.contains(&job.id));
    let taken = all.iter().any(|j| j.id.eq_ignore_ascii_case(&new_id));
    if legs.len() < 2 || raw["runs-on"].as_str() != Some(&used) || waited || taken || job.leaves {
        return None;
    }
    let block = block_of(text, "jobs", &job.id)?;
    let body = &text[block.clone()];
    let end = line_end(text);
    let lines: Vec<&str> = body.lines().collect();
    let child = indent(lines.get(1..)?.iter().find(|l| is_code(l))?);
    // Its own block without `strategy:`.
    let mut copy = Vec::new();
    let mut inside = false;
    for line in &lines[1..] {
        if is_code(line) && indent(line) <= child {
            inside = line.trim_start().starts_with("strategy:");
        }
        if !inside {
            copy.push(line.replace(&used, leg));
        }
    }
    if copy.iter().any(|l| l.contains("matrix.")) {
        return None;
    }
    while copy.last().is_some_and(|l| l.trim().is_empty()) {
        copy.pop();
    }
    if raw["name"].is_null() {
        copy.insert(0, format!("{}name: {} ({leg})", " ".repeat(child), job.id));
    }
    let pad = " ".repeat(indent(lines[0]));
    let mut new = vec![format!("{pad}{}", BLOCK.0), format!("{pad}{new_id}:")];
    new.extend(copy);
    new.push(format!("{pad}{}", BLOCK.1));
    let mut out = text[..block.start].to_string();
    for line in new {
        out.push_str(&line);
        out.push_str(end);
    }
    // The other legs. Only this one line of the job changes.
    let list = format!("{key}: [");
    let mut found = false;
    for line in body.split_inclusive('\n') {
        let bare = bare(line);
        if found || !bare.trim_start().starts_with(&list) {
            out.push_str(line);
            continue;
        }
        found = true;
        let pad = " ".repeat(indent(bare));
        let rest: Vec<&str> = legs.iter().copied().filter(|l| *l != leg).collect();
        out.push_str(&format!(
            "{pad}{BEFORE}{}{end}{pad}{key}: [{}]{ADDED}{}",
            bare.trim_start(),
            rest.join(", "),
            &line[bare.len()..]
        ));
    }
    out.push_str(&text[block.end..]);
    let after: Value = serde_norway::from_str(&out).ok()?;
    let (mut was, mut is) = (raw.clone(), after["jobs"][new_id.as_str()].clone());
    let steps = |v: &Value| serde_norway::to_string(&v["steps"]).unwrap_or_default();
    let same_steps = steps(&was).replace(&used, leg) == steps(&is);
    let left = after["jobs"][job.id.as_str()]["strategy"]["matrix"][key]
        .as_sequence()?
        .len();
    for job in [&mut was, &mut is] {
        let map = job.as_mapping_mut()?;
        for key in ["steps", "strategy", "name", "runs-on"] {
            map.remove(key);
        }
    }
    let jobs = |v: &Value| v["jobs"].as_mapping().map_or(0, |m| m.len());
    (found && same_steps && left + 1 == legs.len() && jobs(&after) == jobs(&parsed) + 1)
        .then_some(out)
        .filter(|_| {
            serde_norway::to_string(&was)
                .ok()
                .map(|t| t.replace(&used, leg))
                == serde_norway::to_string(&is).ok()
        })
}

// ---------------------------------------------------------------------------------------------
// The checks file

/// `.preci.yml` with `steps` among what `check` stands in for. One about the same step, as it was
/// before somebody changed it, goes.
pub fn claim(text: &str, check: &str, steps: &[String]) -> Result<String, String> {
    let by_hand = || {
        format!(
            "preci can't edit the check `{check}` in .preci.yml. Add this line to it by hand: {}",
            replaces(steps)
        )
    };
    claimed(text, check, steps).ok_or_else(by_hand)
}

fn claimed(text: &str, check: &str, steps: &[String]) -> Option<String> {
    let parsed = |t: &str| preci_core::config::parse_config(t).ok();
    let mut was = parsed(text)?;
    let old = std::mem::take(&mut was.checks.get_mut(check)?.replaces);
    let stale = |c: &String| steps.iter().any(|s| without_hash(s) == without_hash(c));
    let mut all: Vec<String> = old.iter().filter(|c| !stale(c)).cloned().collect();
    all.extend(steps.iter().cloned());
    let line = replaces(&all);
    let end = line_end(text);
    let block = block_of(text, "checks", check)?;
    let mut at = block.start;
    let mut there = None;
    for l in text[block.clone()].split_inclusive('\n') {
        if l.trim_start().starts_with("replaces:") {
            there = Some((at, l));
        }
        at += l.len();
    }
    let out = match there {
        None => put(text, "checks", check, &line, None)?,
        // Ours: written again.
        Some((at, l)) if bare(l).ends_with(ADDED) => {
            let mut out = text.to_string();
            let new = format!("{}{line}{ADDED}", " ".repeat(indent(l)));
            out.replace_range(at..at + bare(l).len(), &new);
            out
        }
        Some((_, l)) if l.contains('[') => put(text, "checks", check, &line, Some("replaces:"))?,
        // A list with a line for each. What a person wrote stays.
        Some((at, l)) => {
            let mut out = text[..at + l.len()].to_string();
            let mut pad = None;
            let mut rest = String::new();
            let mut inside = true;
            for item in text[at + l.len()..].split_inclusive('\n') {
                inside &= !is_code(item) || item.trim_start().starts_with("- ");
                if inside && is_code(item) {
                    pad.get_or_insert(indent(item));
                    let claim = bare(item).strip_suffix(ADDED).and_then(item_of);
                    if claim.is_some_and(|c| stale(&c)) {
                        continue;
                    }
                }
                rest.push_str(item);
            }
            for step in steps {
                let pad = " ".repeat(pad?);
                out.push_str(&format!("{pad}- {}{ADDED}{end}", quoted(step)));
            }
            out + &rest
        }
    };
    let mut is = parsed(&out)?;
    let now = std::mem::take(&mut is.checks.get_mut(check)?.replaces);
    (is == was && all.iter().all(|c| now.contains(c))).then_some(out)
}

fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn replaces(steps: &[String]) -> String {
    let quoted: Vec<String> = steps.iter().map(|s| quoted(s)).collect();
    format!("replaces: [{}]", quoted.join(", "))
}

/// `a` of `- "a"`
fn item_of(line: &str) -> Option<String> {
    serde_json::from_str(line.trim_start().strip_prefix("- ")?).ok()
}

/// `.preci.yml` with the choice that GitHub skips pull requests, too.
pub fn skip_pull_requests(text: &str) -> Result<String, String> {
    let end = line_end(text);
    let mut out = text.to_string();
    if let Some(at) = start_of(text, "hosted_pull_requests:") {
        let old = text[at..].lines().next().unwrap_or_default();
        let new = format!("{BEFORE}{old}{end}{PULLS}{ADDED}");
        out.replace_range(at..at + old.len(), &new);
    } else if let Some(at) = start_of(text, "checks:") {
        out.insert_str(at, &format!("{PULLS}{ADDED}{end}"));
    }
    let parsed = |t: &str| preci_core::config::parse_config(t).ok();
    let skips = |c: &Config| c.hosted_pull_requests == PullRequests::Skip;
    let good = parsed(text).zip(parsed(&out)).is_some_and(|(mut was, is)| {
        was.hosted_pull_requests = PullRequests::Skip;
        skips(&is) && was == is
    });
    good.then_some(out).ok_or(format!(
        "preci can't edit .preci.yml. Add this line at its start by hand: {PULLS}"
    ))
}

// ---------------------------------------------------------------------------------------------
// Taking it back

/// `text` without anything that preci added. `default`: the default branch. `Err` when a line isn't
/// what preci would write any more: then nothing can be taken back without losing what somebody
/// changed, and these lines are in it.
pub fn take_out(text: &str, default: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut undo = Undo {
        // The branch may have had another name when the lines were written.
        defaults: lines
            .iter()
            .filter_map(|l| Some(Ours::read(&ours::in_line(l)?)?.default))
            .chain([default.to_string()])
            .collect(),
        blocks: vec![],
        wrong: BTreeSet::new(),
    };
    let out = undo.without(&lines, 0);
    if undo.wrong.is_empty() && !undo.blocks.is_empty() {
        // A job that was split off has to be the one that preci would split off now.
        let made = read(Path::new("."), "x.yml", &out)
            .map(|file| made_blocks(&file, &out))
            .unwrap_or_default();
        for (at, block) in &undo.blocks {
            if !made.contains(block) {
                undo.wrong.insert(*at);
            }
        }
    }
    if !undo.wrong.is_empty() {
        let shown: Vec<String> = undo
            .wrong
            .iter()
            .map(|at| format!("  line {}: {}", at + 1, bare(lines[*at]).trim()))
            .collect();
        return Err(format!(
            "somebody changed what preci wrote there, and preci doesn't throw that away. Change these lines by hand, then run the command again:\n{}",
            shown.join("\n")
        ));
    }
    let valid = |t: &str| serde_norway::from_str::<Value>(t).is_ok();
    if valid(text) && !valid(&out) {
        return Err("without the lines that preci added it is no valid file any more. Remove the lines that end with `added by preci hosted` by hand.".into());
    }
    Ok(out)
}

/// Every job that can be split off, as its lines without the comments around it.
fn made_blocks(file: &HostedFile, text: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for here in [Os::Linux, Os::Macos, Os::Windows] {
        for job in &file.jobs {
            let Some(split) = split_job(text, job, &file.jobs, here) else {
                continue;
            };
            let lines = split.lines().skip_while(|l| l.trim_start() != BLOCK.0);
            let inner = lines.skip(1).take_while(|l| l.trim_start() != BLOCK.1);
            out.push(inner.map(String::from).collect());
        }
    }
    out
}

struct Undo {
    defaults: BTreeSet<String>,
    /// The jobs that were split off, by the line where each starts.
    blocks: Vec<(usize, Vec<String>)>,
    /// Lines that aren't as preci wrote them.
    wrong: BTreeSet<usize>,
}

/// The file in the group that [`concurrency`] writes.
fn file_of_group(line: &str) -> Option<&str> {
    Some(line.strip_prefix("  group: ")?.split_once("-${{")?.0)
}

impl Undo {
    /// `lines` without what preci added. `first`: the number of the first one.
    fn without(&mut self, lines: &[&str], first: usize) -> String {
        let mut out = String::new();
        let mut at = 0;
        while at < lines.len() {
            let line = lines[at];
            let code = bare(line).trim_start();
            if code == BLOCK.0 {
                let rest = lines[at + 1..].iter().map(|l| bare(l).trim_start());
                let next = rest.clone().position(|l| l == BLOCK.0 || l == BLOCK.1);
                if let Some(len) = next.filter(|n| rest.clone().nth(*n) == Some(BLOCK.1)) {
                    let from = at + 1;
                    let inner = self.without(&lines[from..from + len], first + from);
                    let inner = inner.lines().map(String::from).collect();
                    self.blocks.push((first + at, inner));
                    at = from + len + 1;
                    continue;
                }
                self.wrong.insert(first + at);
            } else if code == BLOCK.1 {
                self.wrong.insert(first + at);
            } else if let Some(old) = code.strip_prefix(BEFORE) {
                let next: Vec<&str> = lines[at + 1..].iter().map(|l| bare(l)).collect();
                if let Some(len) = self.replaced(old, &next).filter(|n| *n > 0) {
                    // Only `on:` becomes a block that a line can be added to.
                    if len > 1 {
                        self.grown(&next, len, 0, first + at + 1);
                    }
                    out.push_str(&line[..indent(line)]);
                    out.push_str(old);
                    // The new lines were put before the end of the old one.
                    let last = lines[at + len];
                    out.push_str(&last[bare(last).len()..]);
                    at += len + 1;
                    continue;
                }
                self.wrong.insert(first + at);
            } else {
                let next: Vec<&str> = lines[at..].iter().map(|l| bare(l)).collect();
                match self.added(&next, &out) {
                    Some(0) => {}
                    Some(len) => {
                        if len > 1 {
                            self.grown(&next, len, 0, first + at);
                        } else if code.starts_with("branches:") {
                            self.grown(&next, len, 2, first + at);
                        }
                        at += len;
                        continue;
                    }
                    None => {
                        self.wrong.insert(first + at);
                    }
                }
            }
            out.push_str(line);
            at += 1;
        }
        out
    }

    /// Without the `len` first lines of `next`, one that somebody added below them would belong to
    /// something else, or to nothing. `depth`: how far the block that they are in is indented. `first`:
    /// the number of the first line.
    fn grown(&mut self, next: &[&str], len: usize, depth: usize, first: usize) {
        let more = next.iter().enumerate().skip(len).find(|(_, l)| is_code(l));
        if let Some((at, line)) = more
            && indent(line) > depth
        {
            self.wrong.insert(first + at);
        }
    }

    /// How many of `next` preci wrote in place of `old`.
    fn replaced(&self, old: &str, next: &[&str]) -> Option<usize> {
        let new = next.first()?;
        if old.starts_with("on: [") {
            let same = |default: &String| {
                let lines = filtered(old, default)?;
                next.starts_with(&lines.iter().map(String::as_str).collect::<Vec<_>>())
                    .then_some(lines.len())
            };
            return self.defaults.iter().find_map(same);
        }
        if old.starts_with("if:") {
            let ours = Ours::read(&ours::in_line(new)?)?;
            let as_written = is_line(new, &ours.text());
            return (as_written && ours.own == ours::in_line(old)).then_some(1);
        }
        let new = new.strip_suffix(ADDED)?.trim_start();
        if old.starts_with("replaces:") {
            return only_claims(new, &list_of(old)?.1).then_some(1);
        }
        if old.starts_with("hosted_pull_requests:") {
            return (new == PULLS).then_some(1);
        }
        // One leg less of a matrix.
        let ((key, all), (new_key, left)) = (list_of(old)?, list_of(new)?);
        let one_less = all.iter().any(|leg| {
            let rest = all.iter().filter(|l| *l != leg);
            rest.eq(left.iter())
        });
        (key == new_key && one_less).then_some(1)
    }

    /// How many of `next` preci added. `None`: it isn't as preci wrote it. `out`: what stands before.
    fn added(&self, next: &[&str], out: &str) -> Option<usize> {
        let line = next.first()?;
        let mark = line.strip_suffix(ADDED);
        if let Some(condition) = ours::in_line(line) {
            let as_written = is_line(line, &condition);
            return match Ours::read(&condition) {
                Some(ours) => (as_written && ours.own.is_none()).then_some(1),
                None if mark.is_some() => (condition == AFTER).then_some(1),
                None => (!uses_marks(&condition) && !line.contains(ADDED)).then_some(0),
            };
        }
        let Some(code) = mark else {
            // Somebody wrote something behind it.
            return (!line.contains(ADDED)).then_some(0);
        };
        let ours = match code.trim_start() {
            "concurrency:" => {
                let file = file_of_group(next.get(1)?)?;
                let same = |d: &String| {
                    next.starts_with(&concurrency(file, d).each_ref().map(|l| l.as_str()))
                };
                return self.defaults.iter().any(same).then_some(3);
            }
            PULLS => true,
            list if list.starts_with("replaces: [") => only_claims(list, &[]),
            item if item.starts_with("- ") => item_of(item).is_some_and(|c| is_claim(&c)),
            _ => {
                let after_push = out.lines().last().is_some_and(|l| l.starts_with("  push:"));
                after_push && self.defaults.iter().any(|d| branches(d) == **line)
            }
        };
        ours.then_some(1)
    }
}

/// Whether `line` is the one that preci writes for `condition`, without any other words behind it.
/// preci's own comment may be missing: some tools throw all comments away.
fn is_line(line: &str, condition: &str) -> bool {
    let line = line.trim();
    line.strip_suffix(ADDED).unwrap_or(line) == ours::line(condition)
}

/// Whether `line` is a `replaces:` that has only claims of preci, and of a person only those in `old`.
fn only_claims(line: &str, old: &[String]) -> bool {
    list_of(line).is_some_and(|(key, list)| {
        key == "replaces" && list.iter().all(|c| old.contains(c) || is_claim(c))
    })
}

fn is_claim(text: &str) -> bool {
    without_hash(text) != text
}

/// `key: [a, b]`
fn list_of(line: &str) -> Option<(String, Vec<String>)> {
    let map: Value = serde_norway::from_str(line).ok()?;
    let (key, list) = map.as_mapping()?.iter().next()?;
    let list = list.as_sequence()?.iter();
    let list = list.map(|v| v.as_str().map(String::from));
    Some((key.as_str()?.to_string(), list.collect::<Option<_>>()?))
}

pub(super) fn strip_conditions(file: Option<&mut Value>) {
    let jobs = file
        .and_then(|f| f.get_mut("jobs"))
        .and_then(Value::as_mapping_mut);
    for (_, job) in jobs.into_iter().flatten() {
        if let Some(job) = job.as_mapping_mut() {
            job.remove("if");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Lines

fn line_end(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// `line` without what ends it.
fn bare(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_code(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && !line.starts_with('#')
}

/// Where the line that starts with `start` begins, when it stands at the left edge.
fn start_of(text: &str, start: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(start) {
            return Some(at);
        }
        at += line.len();
    }
    None
}

/// The lines of `section.name` in `text`, from its key up to the next thing beside it.
fn block_of(text: &str, section: &str, name: &str) -> Option<std::ops::Range<usize>> {
    let mut at = start_of(text, &format!("{section}:"))?;
    let mut lines = text[at..].split_inclusive('\n');
    at += lines.next()?.len();
    let (mut own, mut start, mut end) = (None, None, at);
    for line in lines {
        if is_code(line) {
            let depth = indent(line);
            if depth == 0 {
                break;
            }
            let own = *own.get_or_insert(depth);
            if start.is_some() && depth <= own {
                break;
            }
            let key = line
                .trim_start()
                .split('#')
                .next()
                .unwrap_or_default()
                .trim_end();
            let is_it = [
                format!("{name}:"),
                format!("\"{name}\":"),
                format!("'{name}':"),
            ];
            if depth == own && is_it.iter().any(|k| k == key) {
                start = Some(at);
            }
        }
        at += line.len();
        if start.is_some() && is_code(line) {
            end = at;
        }
    }
    start.map(|start| start..end)
}

/// `text` with `line` as the first one of `section.name`, or in place of the line there that starts
/// with `old`.
fn put(text: &str, section: &str, name: &str, line: &str, old: Option<&str>) -> Option<String> {
    let block = block_of(text, section, name)?;
    let end = line_end(text);
    let mut at = block.start;
    let mut lines = text[block].split_inclusive('\n');
    at += lines.next().filter(|l| l.ends_with('\n'))?.len();
    let first = lines.clone().find(|l| is_code(l))?;
    let depth = indent(first);
    let pad = " ".repeat(depth);
    let mut out = text.to_string();
    let Some(old) = old else {
        out.insert_str(at, &format!("{pad}{line}{ADDED}{end}"));
        return Some(out);
    };
    for l in lines {
        if indent(l) == depth && l.trim_start().starts_with(old) {
            let bare = bare(l);
            let new = format!("{pad}{BEFORE}{}{end}{pad}{line}{ADDED}", bare.trim_start());
            out.replace_range(at..at + bare.len(), &new);
            return Some(out);
        }
        at += l.len();
    }
    None
}
