//! What preci found and doesn't run by itself: the commands that a person can pick, and the steps of
//! hosted CI in as few entries as say it.

use std::path::PathBuf;

use preci_core::config::{CheckKind, Where};

use crate::{DiscoveredCheck, NotHere, Note, Source, Why, argv, gaps, make_def, shell, slugify};

/// More steps than this that only hosted CI runs are one entry for each file.
const MOST_STEPS: usize = 5;
/// More files than this are one entry together.
const MOST_FILES: usize = 5;

/// A command that is likely a check, but that preci doesn't run before somebody says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The name to pick it by.
    pub name: String,
    /// What would run here. Not always all of the step.
    pub command: String,
    pub cwd: Option<PathBuf>,
    /// Why nobody runs it unasked.
    pub why: Why,
    /// The part of it that is the reason.
    pub line: String,
    /// All that it runs from the scripts of the repo, each as `name: text`.
    pub script: Vec<String>,
}

/// The checks that a person can pick, tests and linters first.
pub fn offers(found: &[DiscoveredCheck]) -> Vec<Offer> {
    let mut all: Vec<(u8, Offer)> = vec![];
    for check in found {
        let Some((offer, kind)) = offer_of(check) else {
            continue;
        };
        let runs = |c: &DiscoveredCheck| {
            c.def.r#where == Where::Local
                && c.def.cwd == offer.cwd
                && c.def.run.join(" ") == offer.command
        };
        if found.iter().any(runs) {
            continue;
        }
        if !all
            .iter()
            .any(|(_, o)| (&o.command, &o.cwd) == (&offer.command, &offer.cwd))
        {
            all.push((kind, offer));
        }
    }
    all.sort_by_key(|(kind, _)| *kind);
    all.into_iter().map(|(_, offer)| offer).collect()
}

fn offer_of(check: &DiscoveredCheck) -> Option<(Offer, u8)> {
    let Some(Note::NotHere(reason)) = &check.note else {
        return None;
    };
    let whole = check.def.run.join(" ");
    // A secret or a setting that only GitHub gives the step: it can still run without.
    let bare = reason.why == Why::OnlyOnGitHub
        && !["${{", "GITHUB_", "RUNNER_"]
            .iter()
            .any(|v| whole.contains(v));
    let command = match &reason.check {
        _ if reason.why.may_be_a_check() || bare => whole,
        // The step itself does more than check.
        Some(part) => part.clone(),
        None => return None,
    };
    // It has a value that nobody here knows, or nothing that looks like a check.
    if command.contains("${{") || shell::commands(&command).is_none() {
        return None;
    }
    let kinds = gaps::kinds(&command);
    let order = match (&kinds[..], reason.why) {
        (kinds, _) if kinds.contains(&CheckKind::Test) => 0,
        ([_, ..], _) => 1,
        (_, Why::EndToEnd) => 2,
        _ => return None,
    };
    let offer = Offer {
        name: check.name.clone(),
        command,
        cwd: check.def.cwd.clone(),
        why: reason.why,
        line: reason.line.clone(),
        script: reason.script.clone(),
    };
    Some((offer, order))
}

/// Why the check called `name` is no offer, when it is because it would do harm.
pub fn refused<'a>(found: &'a [DiscoveredCheck], name: &str) -> Option<&'a NotHere> {
    if offers(found).iter().any(|o| o.name == name) {
        return None;
    }
    found.iter().find_map(|c| match &c.note {
        Some(Note::NotHere(n)) if c.name == name && n.why.does_harm() => Some(n),
        _ => None,
    })
}

/// Makes the offer called `name` a check that runs here. `false` when there is none.
pub fn pick(found: &mut [DiscoveredCheck], name: &str) -> bool {
    let Some(offer) = offers(found).into_iter().find(|o| o.name == name) else {
        return false;
    };
    let Some(check) = found.iter_mut().find(|c| c.name == name) else {
        return false;
    };
    if offer.command != check.def.run.join(" ") {
        check.def.run = vec![offer.command];
        check.def.shell = true;
    }
    check.def.env.retain(|_, value| !value.contains("${{"));
    check.def.r#where = Where::Local;
    check.note = None;
    true
}

/// The same checks with one entry for each workflow instead of one for each of its steps that only
/// hosted CI runs, once these are many. The entry stays required, so that signoff knows that hosted
/// CI checks more than this computer.
pub fn grouped(found: Vec<DiscoveredCheck>) -> Vec<DiscoveredCheck> {
    let hosted = |c: &DiscoveredCheck| {
        c.source == Source::Workflow && c.def.r#where == Where::Remote && c.is_check()
    };
    if found.iter().filter(|c| hosted(c)).count() <= MOST_STEPS {
        return found;
    }
    let (steps, mut out): (Vec<_>, Vec<_>) = found.into_iter().partition(hosted);
    let mut files: Vec<(String, usize)> = vec![];
    for step in &steps {
        let file = step.origin.split('#').next().unwrap_or(&step.origin);
        match files.iter_mut().find(|(f, _)| f == file) {
            Some((_, count)) => *count += 1,
            None => files.push((file.to_string(), 1)),
        }
    }
    if files.len() > MOST_FILES {
        files = vec![(".github/workflows".to_string(), steps.len())];
    }
    for (file, count) in files {
        let stem = file.rsplit('/').next().unwrap_or(&file);
        let stem = stem.trim_end_matches(".yaml").trim_end_matches(".yml");
        let mut name = format!("hosted/{}", slugify(stem));
        while out.iter().any(|c| c.name == name) {
            name.push_str("-2");
        }
        let mut def = make_def(argv(&[&file]), false, CheckKind::Other);
        def.r#where = Where::Remote;
        out.push(DiscoveredCheck {
            name,
            def,
            source: Source::Workflow,
            origin: file,
            note: Some(Note::Steps(count)),
        });
    }
    out
}
