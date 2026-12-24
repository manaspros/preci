//! Review E: can a condition stop the server that reads it?
//!
//! Each condition runs in a process of its own, because a stack overflow ends the whole process and
//! `catch_unwind` doesn't see it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use preci_when::{Change, MAX_FILES, When};

/// What tokio gives the threads that the server's work runs on.
const STACK: usize = 2 * 1024 * 1024;

fn large() -> Change {
    // Just under the 128 KiB that are still evaluated.
    let mut files: Vec<String> = (0..MAX_FILES - 1).map(|i| format!("f{i}")).collect();
    files.push(format!("z{}", "a".repeat(120_000)));
    Change {
        repo: "github.com/acme/app".into(),
        branch: "b".into(),
        files: Some(files),
    }
}

/// Not a test by itself: reads the condition in `REVIEW_E_WHEN` and evaluates it.
#[test]
fn child() {
    let Ok(text) = std::env::var("REVIEW_E_WHEN") else {
        return;
    };
    let work = move || {
        let start = Instant::now();
        let parsed = When::parse(&text);
        println!(
            "PARSED ok={} ms={}",
            parsed.is_ok(),
            start.elapsed().as_millis()
        );
        if let Ok(when) = parsed {
            let start = Instant::now();
            let holds = when.holds(&large());
            println!("HOLDS {holds} ms={}", start.elapsed().as_millis());
        }
    };
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(work)
        .unwrap()
        .join()
        .unwrap();
}

/// How the child ended, or `None` if it was still busy after `limit`.
fn run(text: &str, limit: Duration) -> (Option<bool>, String, Duration) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--nocapture"])
        .env("REVIEW_E_WHEN", text)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let ended = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status.success());
        }
        if start.elapsed() > limit {
            child.kill().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let took = start.elapsed();
    let out = child.wait_with_output().unwrap();
    let said: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("PARSED") || l.contains("HOLDS"))
        .map(str::to_string)
        .collect();
    (ended, said.join("; "), took)
}

#[test]
fn e_no_condition_overflows_the_stack() {
    let n = 1000;
    let cases = [
        (
            "parentheses",
            format!("{}true{}", "(".repeat(n), ")".repeat(n)),
        ),
        ("lists", format!("{}{} == []", "[".repeat(n), "]".repeat(n))),
        ("not", format!("{}true", "!".repeat(2040))),
        ("minus", format!("{}1 == 1", "-".repeat(2030))),
        ("selects", format!("repo{}", ".a".repeat(n))),
        ("indexes", format!("files{}", "[0]".repeat(670))),
        ("ors", vec!["true"; 250].join("||")),
        ("ands", vec!["true"; 250].join("&&")),
        ("ternaries", format!("{}true", "true?true:".repeat(200))),
        ("subtractions", format!("1{} == 1", "-1".repeat(n))),
        (
            "maps",
            format!("{}1{} == 1", "{1:".repeat(400), "}".repeat(400)),
        ),
        (
            "calls",
            format!("{}1{} == 1", "int(".repeat(400), ")".repeat(400)),
        ),
    ];
    let mut bad = Vec::new();
    for (name, text) in cases {
        assert!(text.len() <= 2048, "{name}");
        let (ended, said, took) = run(&text, Duration::from_secs(30));
        println!("{name}: {ended:?} after {took:?}: {said}");
        if ended != Some(true) {
            bad.push(name);
        }
    }
    assert!(bad.is_empty(), "these end or block the process: {bad:?}");
}

#[test]
fn e_no_condition_takes_long() {
    // Every regex is compiled again in each step of the loop.
    let regex = r#"files.all(f, !f.matches("(\\pL{40}){20}x"))"#;
    let scan = r#"files.all(a, files.exists(b, b.contains("ab") || b.contains("ac") || b.contains("ad")) || true)"#;
    let cases = [
        ("one regex in a loop", regex.to_string()),
        ("many regexes in loops", vec![regex; 40].join(" && ")),
        ("scans in a loop in a loop", vec![scan; 20].join(" && ")),
    ];
    let mut slow = Vec::new();
    for (name, text) in cases {
        assert!(text.len() <= 2048, "{name}: {}", text.len());
        let (ended, said, took) = run(&text, Duration::from_secs(60));
        println!("{name}: {ended:?} after {took:?}: {said}");
        if ended != Some(true) || took > Duration::from_secs(5) {
            slow.push(format!("{name}: {took:?}"));
        }
    }
    assert!(slow.is_empty(), "{slow:?}");
}
