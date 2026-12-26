//! Which processes are a check's own, on Linux and macOS, where no job object holds them.
//!
//! They are those of its process group, those that carry its mark in [`TREE`], and all that one of
//! these started. The group alone is not enough: pnpm gives a script a group of its own, and
//! whatever calls `setsid` leaves it too. The mark stays with a process whose parent has ended. A
//! program that was there before the check has none of the three, such as the daemon of a build tool
//! that a check only talks to.
//!
//! A process is missed that left the group, lost its parent, and also has no mark: it emptied its
//! environment, runs as another user, or is a program of macOS itself, whose environment the system
//! shows nobody.
//!
//! Memory is measured and a stop is done with the same three rules, and [`GUARD`] is them in shell.

#![cfg_attr(windows, allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The variable with the marks of the checks that a process belongs to: `:<mark>:`, and in front
/// of it those of the checks around this preci.
pub(crate) const TREE: &str = "PRECI_TREE";

#[derive(Debug, Clone)]
pub(crate) struct Own {
    pub group: u32,
    pub mark: String,
}

/// A mark that no other check has, also none of an earlier preci with the same process id.
pub(crate) fn new_mark() -> String {
    static STARTED: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    format!(
        "{}.{}.{}",
        std::process::id(),
        now.map_or(0, |since| since.as_nanos()),
        STARTED.fetch_add(1, Ordering::Relaxed)
    )
}

pub(crate) fn value_of_tree(around: &str, mark: &str) -> String {
    format!("{around}:{mark}:")
}

fn has_mark(variable: &str, mark: &str) -> bool {
    variable
        .strip_prefix(TREE)
        .and_then(|rest| rest.strip_prefix('='))
        .is_some_and(|value| value.split(':').any(|one| one == mark))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Row {
    pub id: u32,
    pub parent: u32,
    pub group: u32,
    pub marked: bool,
    /// Memory in bytes, where the list of the system says it.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub rss: u64,
}

/// The rows of `all` that belong to the check of `group`.
fn of_check(all: &[Row], group: u32) -> HashSet<u32> {
    let mut children = HashMap::<u32, Vec<u32>>::new();
    for row in all {
        children.entry(row.parent).or_default().push(row.id);
    }
    let first = all.iter().filter(|r| r.group == group || r.marked);
    let mut next: Vec<u32> = first.map(|r| r.id).collect();
    let mut found = HashSet::new();
    while let Some(id) = next.pop() {
        if found.insert(id) {
            next.extend(children.get(&id).into_iter().flatten());
        }
    }
    found
}

/// The parent and the process group in `/proc/<pid>/stat`. The name before them may hold spaces
/// and brackets.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parent_and_group(stat: &str) -> Option<(u32, u32)> {
    let after = &stat[stat.rfind(')')? + 1..];
    let mut words = after.split_whitespace().skip(1);
    Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
}

/// A line of `ps -axEww -o pid=,ppid=,pgid=,rss=,command=`: the environment is behind the command.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn row_of_ps(line: &str, mark: &str) -> Option<Row> {
    let mut words = line.split_whitespace();
    let mut number = || words.next()?.parse::<u64>().ok();
    let (id, parent, group, kb) = (number()?, number()?, number()?, number()?);
    Some(Row {
        id: u32::try_from(id).ok()?,
        parent: u32::try_from(parent).ok()?,
        group: u32::try_from(group).ok()?,
        marked: words.any(|word| has_mark(word, mark)),
        rss: kb * 1024,
    })
}

/// The processes of the check now. `None`: the system didn't say.
#[cfg(target_os = "linux")]
pub(crate) fn members(own: &Own) -> Option<Vec<Row>> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let stat = std::fs::read_to_string(entry.path().join("stat"));
        if let Some((parent, group)) = stat.ok().as_deref().and_then(parent_and_group) {
            all.push(Row {
                id,
                parent,
                group,
                marked: false,
                rss: 0,
            });
        }
    }
    // Only the environment of what the group doesn't explain is read.
    let known = of_check(&all, own.group);
    for row in all.iter_mut().filter(|r| !known.contains(&r.id)) {
        row.marked = std::fs::read(format!("/proc/{}/environ", row.id)).is_ok_and(|environ| {
            environ
                .split(|byte| *byte == 0)
                .any(|v| std::str::from_utf8(v).is_ok_and(|v| has_mark(v, &own.mark)))
        });
    }
    let found = of_check(&all, own.group);
    all.retain(|r| found.contains(&r.id));
    Some(all)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn members(own: &Own) -> Option<Vec<Row>> {
    let mut cmd = preci_core::proc::system("ps");
    cmd.args(["-axEww", "-o", "pid=,ppid=,pgid=,rss=,command="]);
    let said = crate::machine::told_by(&mut cmd)?;
    let mut all: Vec<Row> = said
        .lines()
        .filter_map(|line| row_of_ps(line, &own.mark))
        .collect();
    let found = of_check(&all, own.group);
    all.retain(|r| found.contains(&r.id));
    Some(all)
}

/// Kill all of the check's processes (best effort).
///
/// Each is first stopped, and the list is taken again until it has nothing new, so that none can
/// start another behind our back. A stopped process can't end by itself, so its number can't pass
/// to a stranger between the last look and the kill.
#[cfg(unix)]
pub(crate) fn end(own: &Own) {
    use rustix::process::Signal;
    let send = |id: u32, signal| {
        let id = i32::try_from(id)
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        if let Some(id) = id {
            let _ = rustix::process::kill_process(id, signal);
        }
    };
    let me = std::process::id();
    let now = || members(own).map(|all| all.iter().map(|r| r.id).collect::<HashSet<_>>());
    let mut held = HashSet::new();
    for _ in 0..20 {
        let new: Vec<u32> = now()
            .unwrap_or_default()
            .into_iter()
            .filter(|id| *id != me && !held.contains(id))
            .collect();
        if new.is_empty() {
            break;
        }
        for id in new {
            send(id, Signal::STOP);
            held.insert(id);
        }
    }
    let still = now();
    for id in held {
        // One that is not the check's any more was another process from the start of the stop.
        let ours = still.as_ref().is_none_or(|still| still.contains(&id));
        send(id, if ours { Signal::KILL } else { Signal::CONT });
    }
}

/// The same when preci is killed and can't do it itself. `$1` is the group, `$2` the mark. It reads
/// from a pipe which only preci holds: a line means that all is well, and the end of the pipe that
/// preci is gone.
pub(crate) const GUARD: &str = r#"read -r line && exit 0
group=$1 mark=":$2:" PATH=$PATH:/bin:/usr/bin
table() {
  if [ -r /proc/self/stat ]; then
    for file in /proc/[0-9]*/stat; do
      s=
      read -r s 2>/dev/null <"$file"
      id=${s%% *}
      set -- ${s##*") "}
      [ -z "$s" ] || echo "p $id $2 $3"
    done
    grep -l -a -F -e "$mark" /proc/[0-9]*/environ 2>/dev/null |
      while IFS=/ read -r _ _ id _; do echo "m $id"; done
  else
    ps -axEww -o pid=,ppid=,pgid=,command= | awk -v mark="$mark" '{
      print "p", $1, $2, $3
      for (i = 4; i <= NF; i++) if (index($i, "PRECI_TREE=") == 1 && index($i, mark)) print "m", $1
    }'
  fi
}
own() {
  table | awk -v group="$group" '
    $1 == "m" { found[$2] = 1; next }
    { parent[$2] = $3; if ($4 == group) found[$2] = 1 }
    END {
      do {
        more = 0
        for (id in parent) if (!(id in found) && (parent[id] in found)) { found[id] = 1; more = 1 }
      } while (more)
      for (id in found) print id
    }'
}
held=' '
for round in 1 2 3 4 5 6 7 8 9 10; do
  new=
  for id in $(own); do
    case $held in *" $id "*) ;; *) new="$new $id" ;; esac
  done
  [ -n "$new" ] || break
  kill -STOP $new 2>/dev/null
  held="$held${new# } "
done
still=" $(own | tr '\n' ' ') "
for id in $held; do
  case $still in
    *" $id "*) kill -9 "$id" 2>/dev/null ;;
    *) kill -CONT "$id" 2>/dev/null ;;
  esac
done
# Without `--` before the group: the `kill` of dash takes it for a process.
kill -9 "-$group" 2>/dev/null"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u32, parent: u32, group: u32, marked: bool) -> Row {
        Row {
            id,
            parent,
            group,
            marked,
            rss: 0,
        }
    }

    #[test]
    fn a_check_is_its_group_its_mark_and_what_they_started() {
        let all = [
            row(10, 1, 10, false),
            // Left the group, its parent lives.
            row(11, 10, 11, false),
            row(12, 11, 11, false),
            // Left the group and lost its parent.
            row(20, 1, 20, true),
            row(21, 20, 20, false),
            // Was there before.
            row(30, 1, 30, false),
            row(31, 30, 30, false),
        ];
        let mut found: Vec<u32> = of_check(&all, 10).into_iter().collect();
        found.sort_unstable();
        assert_eq!(found, [10, 11, 12, 20, 21]);
    }

    #[test]
    fn a_name_with_spaces_and_brackets() {
        assert_eq!(parent_and_group("7 (a) b (c) S 3 5 5 0"), Some((3, 5)));
    }

    #[test]
    fn a_mark_is_found_among_those_of_the_checks_around() {
        let outer = value_of_tree("", "1.2.0");
        let inner = value_of_tree(&outer, "3.4.0");
        let line = |env: &str| format!(" 9 1 9 4 /bin/node x.js HOME=/h {env}");
        for mark in ["1.2.0", "3.4.0"] {
            let row = row_of_ps(&line(&format!("{TREE}={inner}")), mark).unwrap();
            assert!(row.marked && row.rss == 4096, "{row:?}");
        }
        assert!(
            !row_of_ps(&line(&format!("{TREE}={outer}")), "3.4.0")
                .unwrap()
                .marked
        );
        // The mark as an argument, as the guard has it, is no mark.
        assert!(!row_of_ps(&line(":1.2.0:"), "1.2.0").unwrap().marked);
    }
}
