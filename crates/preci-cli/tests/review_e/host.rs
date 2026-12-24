//! Review E, included from `tests/host.rs` for its world.

use super::*;

fn passed(done: &Laptop, name: &str) -> bool {
    done.statuses() == [(name.to_string(), "Passed".to_string())]
}

/// `made` stands for anything that a commit's own code writes into an ignored folder while it runs.
#[test]
fn e_a_commit_does_not_see_files_that_another_commit_left() {
    let w = World::new(|_| {
        check("make", "--touch-file, node_modules/made.js")
            + &check(
                "test",
                "--wait-for-file, node_modules/made.js, --wait-cap-ms, \"200\"",
            )
    });
    w.trusted(&[]);
    std::fs::create_dir_all(w.clone.path().join("node_modules")).unwrap();
    w.write("node_modules/keep.js", "\n");
    w.write(".gitignore", "node_modules/\n");
    git(
        w.clone.path(),
        &["add", "-f", ".gitignore", "node_modules/keep.js"],
    );
    git(w.clone.path(), &["commit", "-q", "-m", "one"]);
    let _host = w.start_host();
    let done = w.ask(&["test"]);
    assert!(
        !passed(done.is("done"), "test"),
        "the file is not there yet"
    );
    let done = w.ask(&["make"]);
    assert!(passed(done.is("done"), "make"));

    w.write("feature.txt", "another commit\n");
    w.commit();
    let done = w.ask(&["test"]);
    assert!(
        !passed(done.is("done"), "test"),
        "it passed with a file that only the earlier commit made"
    );
}

/// `prepare` says that it undoes what a check did to the mirror.
#[test]
fn e_a_check_cannot_make_the_next_job_run_a_program_outside_its_checks() {
    let mut url = String::new();
    let mut ssh = String::new();
    let w = World::new(|signs| {
        let tool = slashes(&fake_tool_path());
        ssh = format!("'{tool}' --touch-file '{}' #", slashes(&signs.join("ran")));
        exits("test", 0)
    });
    // The host fetches from this folder. From now on git takes it for an ssh address.
    url.push_str(&format!(
        "url.ssh://nowhere/.insteadOf={}",
        slashes(w.remote.path())
    ));
    let (key, value) = url.split_once('=').unwrap();
    let line = |name: &str, key: &str, value: &str| {
        let words = [key, value].map(|word| serde_json::to_string(word).unwrap());
        format!(
            "  {name}: {{ run: [git, config, --local, {}, {}], where: host }}\n",
            words[0], words[1]
        )
    };
    let checks =
        exits("test", 0) + &line("one", key, value) + &line("two", "core.sshCommand", &ssh);
    w.release(2, &checks, &w.signer);
    w.trusted(&[]);
    let _host = w.start_host();
    let done = w.ask(&["one", "two"]);
    done.is("done");
    assert!(!w.sign("ran").exists());

    w.write("feature.txt", "somebody else's commit\n");
    w.commit();
    let next = w.ask(&["test"]);
    println!("the next job: {} {}", next.how, next.body);
    assert!(
        !w.sign("ran").exists(),
        "the host itself ran a program that an earlier check chose"
    );
    // And the check did not break the host for everyone after it.
    assert!(passed(next.is("done"), "test"));
}

/// Other ways to lead git away: a config in another place, and a commit that stands for another.
#[test]
fn e_a_check_cannot_lead_the_next_job_to_other_files() {
    let w = World::new(|_| exits("test", 0));
    let p = w.clone.path();
    w.write("own.txt", "mine\n");
    w.commit();
    let good = w.head();
    git(p, &["rm", "-q", "own.txt"]);
    w.commit();
    let bad = w.head();
    let checks = check("own", "--wait-for-file, own.txt, --wait-cap-ms, \"200\"")
        + &format!(
            "  replace: {{ run: [git, update-ref, refs/replace/{bad}, {good}], where: host }}\n"
        )
        + &exits("test", 0);
    w.release(2, &checks, &w.signer);
    w.trusted(&[]);
    let _host = w.start_host();
    // `good` is fetched too, as a parent.
    assert!(!passed(w.ask(&["own"]).is("done"), "own"));
    let done = w.ask(&["replace"]);
    assert!(passed(done.is("done"), "replace"), "{}", done.body);
    assert!(!passed(w.ask(&["own"]).is("done"), "own"));

    // What a check could write there.
    let elsewhere = tempfile::tempdir().unwrap();
    git(elsewhere.path(), &["init", "-q", "--bare"]);
    let copy = the_copy(w.host.path());
    std::fs::write(copy.join("commondir"), slashes(elsewhere.path())).unwrap();
    std::fs::write(copy.join("HEAD"), "nothing").unwrap();
    let done = w.ask(&["test"]);
    assert!(passed(done.is("done"), "test"), "{}", done.body);
}

/// The host's copy of the one repo.
fn the_copy(host: &Path) -> PathBuf {
    let only = |dir: PathBuf| {
        let mut entries = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path());
        entries.find(|p| p.is_dir()).unwrap()
    };
    only(only(host.join("preci/hosts")).join("mirrors"))
}

/// A beat every 50 ms here. In real life there is one every 15 seconds, and a lease of 60.
#[test]
fn e_beats_go_on_while_the_files_are_checked_out() {
    let w = World::new(|_| exits("test", 0));
    w.trusted(&[]);
    for folder in 0..40 {
        let dir = w.clone.path().join(format!("many/{folder}"));
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..100 {
            std::fs::write(
                dir.join(format!("{file}.txt")),
                format!("{folder} {file}\n"),
            )
            .unwrap();
        }
    }
    w.commit();
    let _host = w.start_host();
    let mut laptop = w.start_laptop(&["test"]);
    let mut longest = 0;
    while laptop.runs() {
        let left = w.server.sql(
            "SELECT CAST(lease_until AS TEXT) AS it FROM host_jobs WHERE state = 'running'",
            &[],
        );
        if let Some(until) = left.first() {
            let silent = 60 - (until.parse::<i64>().unwrap() - w.server.app.clock.now());
            longest = longest.max(silent);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let done = read_laptop(&laptop.output());
    assert!(passed(done.is("done"), "test"));
    println!("longest silence: {longest} s for 4000 small files");
    assert!(longest <= 2, "no beat for {longest} seconds");
}
