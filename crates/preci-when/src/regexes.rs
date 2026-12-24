//! The regexes of a condition, each built once, when the condition is parsed.
//!
//! `cel` builds the regex of `matches` again in every step of a loop. A large one takes a tenth of a
//! second, so a loop over the changed files would take half a minute.

use cel::common::ast::{EntryExpr, Expr, IdedEntryExpr, IdedExpr, LiteralValue};
use regex::{Regex, RegexBuilder};

/// Takes the place of `matches`, with a number in [`Built`] instead of a pattern. Nobody can write
/// this name in a condition.
pub(crate) const MATCHES: &str = "@matches";
/// The largest regexes of one condition together, as the `regex` crate counts them.
const MAX_BYTES: usize = 1 << 18;

/// Each regex, and its size to the next power of two.
pub(crate) type Built = Vec<(Regex, u64)>;

pub(crate) enum Problem {
    /// A regex is invalid, or they are too large. The condition can't be evaluated, so its check runs.
    Unusable,
    /// The condition is refused, and this is why.
    Refused(String),
}

/// Build every regex in `condition` and put its number in place of the pattern.
pub(crate) fn build(condition: &mut IdedExpr) -> Result<Built, Problem> {
    let mut built = Built::new();
    visit(condition, &mut built, &mut 0)?;
    Ok(built)
}

fn visit(e: &mut IdedExpr, built: &mut Built, total: &mut usize) -> Result<(), Problem> {
    match &mut e.expr {
        Expr::Call(call) => {
            for part in call
                .target
                .iter_mut()
                .map(|t| &mut **t)
                .chain(&mut call.args)
            {
                visit(part, built, total)?;
            }
            if call.func_name != "matches" {
                return Ok(());
            }
            let Some(Expr::Literal(LiteralValue::String(pattern))) =
                call.args.last().map(|last| &last.expr)
            else {
                return Err(Problem::Refused(
                    "calls `matches` with a pattern that isn't written out, so it could be any"
                        .into(),
                ));
            };
            let (regex, bytes) = regex(pattern.inner(), MAX_BYTES - *total)?;
            *total += bytes;
            let number = i64::try_from(built.len()).map_err(|_| Problem::Unusable)?;
            built.push((regex, bytes as u64));
            if let Some(last) = call.args.last_mut() {
                last.expr = Expr::Literal(LiteralValue::Int(number.into()));
            }
            // `text.matches(p)` and `matches(text, p)` are the same.
            if let Some(text) = call.target.take() {
                call.args.insert(0, *text);
            }
            call.func_name = MATCHES.into();
        }
        Expr::Comprehension(c) => {
            for part in [
                &mut c.iter_range,
                &mut c.accu_init,
                &mut c.loop_cond,
                &mut c.loop_step,
                &mut c.result,
            ] {
                visit(part, built, total)?;
            }
        }
        Expr::Select(select) => visit(&mut select.operand, built, total)?,
        Expr::List(list) => {
            for part in &mut list.elements {
                visit(part, built, total)?;
            }
        }
        Expr::Map(map) => entries(&mut map.entries, built, total)?,
        Expr::Struct(s) => entries(&mut s.entries, built, total)?,
        Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => {}
    }
    Ok(())
}

fn entries(
    entries: &mut [IdedEntryExpr],
    built: &mut Built,
    total: &mut usize,
) -> Result<(), Problem> {
    for entry in entries {
        match &mut entry.expr {
            EntryExpr::MapEntry(entry) => {
                visit(&mut entry.key, built, total)?;
                visit(&mut entry.value, built, total)?;
            }
            EntryExpr::StructField(field) => visit(&mut field.value, built, total)?,
        }
    }
    Ok(())
}

/// The regex, and its size to the next power of two.
fn regex(pattern: &str, most: usize) -> Result<(Regex, usize), Problem> {
    let mut limit = 1024;
    while limit <= most {
        let mut builder = RegexBuilder::new(pattern);
        match builder.size_limit(limit).dfa_size_limit(MAX_BYTES).build() {
            Ok(regex) => return Ok((regex, limit)),
            Err(regex::Error::CompiledTooBig(_)) => limit *= 2,
            Err(_) => return Err(Problem::Unusable),
        }
    }
    Err(Problem::Unusable)
}
