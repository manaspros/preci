//! How much memory and work a condition can take at most, worked out before it is evaluated.
//!
//! The server evaluates what people write in their repos, over file names that anyone who opens a PR
//! chooses. The number of loop steps alone doesn't bound that: one step can join long texts, or search
//! one for many patterns.

use std::collections::HashMap;

use cel::common::ast::{Expr, IdedEntryExpr, IdedExpr, LiteralValue};

use crate::regexes::{Built, MATCHES};
use crate::{Change, MAX_ITERATIONS, parts};

/// The most bytes that one value may have.
const MAX_VALUE_BYTES: u64 = 16 << 20;
/// The most work, in bytes copied, compared or built.
const MAX_WORK: u64 = 256 << 20;
/// A little more than what a value takes besides its text.
const VALUE_BYTES: u64 = 64;

/// Functions that answer with a yes or no, or a number.
const SMALL: [&str; 17] = [
    "_==_",
    "_!=_",
    "_<_",
    "_<=_",
    "_>_",
    "_>=_",
    "_&&_",
    "_||_",
    "!_",
    "@in",
    "_in_",
    "@not_strictly_false",
    "size",
    "startsWith",
    "endsWith",
    "contains",
    "type",
];

/// The largest value that an expression can have.
#[derive(Debug, Clone, Copy, Default)]
struct Bound {
    bytes: u64,
    /// Of a list or map: the number of elements, and the bytes of the largest one.
    len: u64,
    element: u64,
}

impl Bound {
    fn text(len: usize) -> Bound {
        Bound::any(VALUE_BYTES.saturating_add(len as u64))
    }

    /// Something of which only the size is known. It may be a list.
    fn any(bytes: u64) -> Bound {
        Bound {
            bytes,
            len: bytes / VALUE_BYTES,
            element: bytes,
        }
    }

    fn list(items: impl Iterator<Item = Bound>) -> Bound {
        let mut list = Bound {
            bytes: VALUE_BYTES,
            ..Bound::default()
        };
        for item in items {
            list.bytes = list.bytes.saturating_add(item.bytes);
            list.len += 1;
            list.element = list.element.max(item.bytes);
        }
        list
    }

    fn join(self, other: Bound) -> Bound {
        Bound {
            bytes: self.bytes.saturating_add(other.bytes),
            len: self.len.saturating_add(other.len),
            element: self.element.max(other.element),
        }
    }

    fn times(self, n: u64) -> Bound {
        Bound {
            bytes: self.bytes.saturating_mul(n),
            len: self.len.saturating_mul(n),
            element: self.element,
        }
    }

    fn either(self, other: Bound) -> Bound {
        Bound {
            bytes: self.bytes.max(other.bytes),
            len: self.len.max(other.len),
            element: self.element.max(other.element),
        }
    }
}

struct Estimate<'a> {
    names: HashMap<&'a str, Bound>,
    regexes: &'a Built,
    work: u64,
    largest: u64,
}

/// Whether the condition stays inside the limits for this change.
pub(crate) fn fits(
    condition: &IdedExpr,
    regexes: &Built,
    change: &Change,
    files: &[String],
) -> bool {
    let files = files.iter().map(|f| Bound::text(f.len()));
    let mut estimate = Estimate {
        names: HashMap::from([
            ("repo", Bound::text(change.repo.len())),
            ("branch", Bound::text(change.branch.len())),
            ("files", Bound::list(files)),
        ]),
        regexes,
        work: 0,
        largest: 0,
    };
    estimate.of(condition, 1);
    estimate.work <= MAX_WORK && estimate.largest <= MAX_VALUE_BYTES
}

impl<'a> Estimate<'a> {
    /// The bound of `e`, which is evaluated up to `times` times.
    fn of(&mut self, e: &'a IdedExpr, times: u64) -> Bound {
        let bound = match &e.expr {
            Expr::Unspecified => Bound::any(VALUE_BYTES),
            Expr::Literal(literal) => match literal {
                LiteralValue::String(text) => Bound::text(text.inner().len()),
                LiteralValue::Bytes(bytes) => Bound::text(bytes.inner().len()),
                _ => Bound::any(VALUE_BYTES),
            },
            // The names of types are the only others, see `check_names`.
            Expr::Ident(name) => {
                let known = self.names.get(name.as_str());
                known.copied().unwrap_or(Bound::any(VALUE_BYTES))
            }
            Expr::Select(select) => {
                let operand = self.of(&select.operand, times);
                Bound::any(operand.bytes)
            }
            Expr::List(list) => {
                let items: Vec<Bound> = list.elements.iter().map(|e| self.of(e, times)).collect();
                Bound::list(items.into_iter())
            }
            Expr::Map(map) => self.entries(&map.entries, times),
            Expr::Struct(s) => self.entries(&s.entries, times),
            Expr::Call(call) => {
                let target = call.target.iter().map(|t| &**t);
                let args: Vec<&IdedExpr> = target.chain(&call.args).collect();
                let bounds: Vec<Bound> = args.iter().map(|a| self.of(a, times)).collect();
                let all = bounds.iter().fold(Bound::default(), |sum, b| sum.join(*b));
                self.charge(all.bytes, times);
                match (call.func_name.as_str(), bounds.as_slice()) {
                    ("_+_", _) => all,
                    ("_?_:_", [_, yes, no]) => yes.either(*no),
                    (MATCHES, [text, _]) => {
                        let number = args.get(1).and_then(|n| number(n));
                        let built = number.and_then(|n| self.regexes.get(n));
                        let size = built.map_or(MAX_WORK, |(_, size)| *size);
                        // At worst, a search tries every part of the regex at every byte.
                        self.charge(text.bytes.saturating_mul(size / 256 + 1), times);
                        Bound::any(VALUE_BYTES)
                    }
                    (name, _) if SMALL.contains(&name) => Bound::any(VALUE_BYTES),
                    // No other function makes more than it was given, except for a number as text.
                    _ => Bound::any(all.bytes.saturating_add(8 * VALUE_BYTES)),
                }
            }
            Expr::Comprehension(c) => {
                let range = self.of(&c.iter_range, times);
                let start = self.of(&c.accu_init, times);
                // The iteration limit counts the steps of all loops together.
                let steps = times.saturating_mul(range.len).min(MAX_ITERATIONS);

                let element = Bound::any(range.element);
                let vars = [Some(&c.iter_var), c.iter_var2.as_ref()];
                let vars = vars.into_iter().flatten();
                let mut outer: Vec<(&str, Option<Bound>)> = vars
                    .map(|v| (v.as_str(), self.names.insert(v, element)))
                    .collect();
                // Only macros write loops, and each adds to its result at most once a step. So the
                // step with an empty result is what one step adds.
                let accu = c.accu_var.as_str();
                outer.push((accu, self.names.insert(accu, Bound::default())));
                let added = self.of(&c.loop_step, steps);
                let result = match c.accu_init.expr {
                    Expr::List(_) => start.join(added.times(range.len)),
                    // `all`, `exists` and `exists_one` keep a yes or no, or a number.
                    _ => Bound::any(VALUE_BYTES),
                };
                self.names.insert(accu, result);
                self.of(&c.loop_cond, steps);
                // Adding to a list copies it.
                self.charge(result.bytes, steps);
                let bound = self.of(&c.result, times);
                for (name, before) in outer.into_iter().rev() {
                    match before {
                        Some(before) => self.names.insert(name, before),
                        None => self.names.remove(name),
                    };
                }
                bound
            }
        };
        self.largest = self.largest.max(bound.bytes);
        self.charge(bound.bytes, times);
        bound
    }

    fn entries(&mut self, entries: &'a [IdedEntryExpr], times: u64) -> Bound {
        let mut items = Vec::new();
        for entry in entries {
            let entry = parts(entry).into_iter();
            items.push(entry.fold(Bound::default(), |sum, e| sum.join(self.of(e, times))));
        }
        Bound::list(items.into_iter())
    }

    fn charge(&mut self, work: u64, times: u64) {
        self.work = self.work.saturating_add(work.saturating_mul(times));
    }
}

fn number(e: &IdedExpr) -> Option<usize> {
    match &e.expr {
        Expr::Literal(LiteralValue::Int(number)) => usize::try_from(*number.inner()).ok(),
        _ => None,
    }
}
