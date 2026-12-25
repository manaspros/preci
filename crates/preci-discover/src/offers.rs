//! What preci found and doesn't run by itself: the commands that a person can pick, and the steps of
//! hosted CI in as few entries as say it.

use std::path::PathBuf;

use preci_core::config::{CheckKind, Where};

use crate::{
    DiscoveredCheck, NotHere, Note, Source, Why, argv, gaps, known, make_def, shell, shows, slugify,
};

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
    /// Whether `script` and `command` are all that is started. For another one a person has to look
    /// into the files first.
    pub whole: bool,
    /// Tests, linters and type checks of which a person has seen the whole text: a sensible answer to
    /// the question.
    pub sensible: bool,
    /// What it checks, by its command or its scripts.
    pub kinds: Vec<CheckKind>,
    /// Stands for the text that is shown here.
    pub mark: String,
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

/// Whether a command or a text behind it is a test.
pub(crate) fn may_test(command: &str, reason: &NotHere) -> bool {
    let texts = reason.script.iter().filter_map(|s| s.split_once(": "));
    let mut all = texts.map(|(_, text)| text).chain([command]);
    all.any(|text| gaps::kinds(text).contains(&CheckKind::Test))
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
    let mut kinds = gaps::kinds(&command);
    // `npm run ci` says nothing, but its text does.
    let texts = reason.script.iter().filter_map(|s| s.split_once(": "));
    if kinds.is_empty() {
        kinds = texts.flat_map(|(_, text)| gaps::kinds(text)).collect();
    }
    let order = match (&kinds[..], reason.why) {
        (kinds, _) if kinds.contains(&CheckKind::Test) => 0,
        ([_, ..], _) => 1,
        (_, Why::EndToEnd) => 2,
        _ if check.source == Source::CiEntry => 1,
        _ => return None,
    };
    let sum = shows::sum_of(reason.sum, &command);
    let folder = check.def.cwd.iter();
    let sum = folder.fold(sum, |s, dir| shows::sum_of(s, &dir.to_string_lossy()));
    // The values that the step sets belong to what is shown.
    let env = check.def.env.iter();
    let sum = env.fold(sum, |s, (name, value)| {
        shows::sum_of(s, &format!("{name}={value}"))
    });
    // `line` names one of them, and a person has to see the others too.
    let mut script = reason.script.clone();
    let unknown = check
        .def
        .env
        .iter()
        .filter(|(name, value)| !known::variable(name, value));
    let unknown = unknown.map(|(name, value)| format!("{name}: {value}"));
    script.extend(unknown.filter(|line| *line != reason.line));
    let unclear = reason.why == Why::Unclear;
    let offer = Offer {
        whole: reason.whole,
        sensible: reason.whole && unclear && !kinds.is_empty(),
        kinds,
        mark: format!("{:08x}", (sum >> 32) ^ (sum & 0xffff_ffff)),
        name: check.name.clone(),
        command,
        cwd: check.def.cwd.clone(),
        why: reason.why,
        line: reason.line.clone(),
        script,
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

/// A person doesn't want the check called `name` here. Hosted CI goes on with it if it has it.
pub fn leave_out(found: &mut Vec<DiscoveredCheck>, name: &str) {
    found.retain(|c| c.name != name || c.source == Source::Workflow);
    for check in found.iter_mut().filter(|c| c.name == name) {
        check.def.r#where = Where::Remote;
    }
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
