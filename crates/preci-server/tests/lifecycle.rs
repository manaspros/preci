//! Starting and stopping the server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use preci_server::jobs::{Job, Jobs};
use preci_server::serve::serve;
use preci_server::settings;
use preci_server::store::{lock_sqlite, open_sqlite};
use preci_server::testutil::test_app;

/// Reads until the server has answered `/healthz`, so that it surely accepted earlier connections.
fn healthz(address: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

/// A request that announces a body and doesn't send it.
fn half_a_request(address: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .write_all(b"POST /api/v1/session HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n")
        .unwrap();
    stream
}

#[test]
fn a_stop_starts_no_new_job_and_waits_only_briefly_for_clients() {
    let mut app = test_app();
    let runs = Arc::new(AtomicUsize::new(0));
    let counter = runs.clone();
    app.jobs = Jobs::with_handler(app.clock.clone(), move |_, job| {
        if *job != Job::Sweep {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            serve(&app, listener, async {
                let _ = stopped.await;
            })
        });
        let _half = half_a_request(&address);
        assert!(healthz(&address).starts_with("HTTP/1.1 200"));
        let asked = Instant::now();
        stop.send(()).unwrap();
        // Past the workers' pause of half a second, while the half request still holds the server.
        std::thread::sleep(Duration::from_millis(1000));
        let job = Job::Evaluate {
            repo: "github.com/acme/app".into(),
            sha: "aaa".into(),
        };
        app.jobs
            .push(app.store.as_ref(), job, app.clock.now())
            .unwrap();
        server.join().unwrap().unwrap();
        assert!(
            asked.elapsed() < Duration::from_secs(9),
            "{:?}",
            asked.elapsed()
        );
    });
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "a job started after the stop"
    );
    // It isn't lost.
    let rows = app
        .store
        .query("SELECT id FROM jobs WHERE job LIKE '%aaa%'", &[]);
    assert_eq!(rows.unwrap().len(), 1);
}

fn binary(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_preci-server"));
    command
        .args(["--listen", "127.0.0.1:0", "--data"])
        .arg(data)
        .env_remove("PRECI_DATABASE_URL")
        .env_remove("PRECI_PUBLIC_URL")
        .env_remove("RUST_LOG")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A server process that is killed when the test ends, and what it has logged.
struct Running {
    process: Child,
    log: Arc<Mutex<String>>,
}

impl Running {
    fn start(command: &mut Command) -> Self {
        let mut process = command.spawn().unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        for pipe in [
            Box::new(process.stdout.take().unwrap()) as Box<dyn Read + Send>,
            Box::new(process.stderr.take().unwrap()),
        ] {
            let log = log.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    *log.lock().unwrap() += &format!("{line}\n");
                }
            });
        }
        Self { process, log }
    }

    /// The first line with `text` in it.
    fn line(&self, text: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = self.log.lock().unwrap().clone();
            if let Some(line) = log.lines().find(|line| line.contains(text)) {
                return line.to_string();
            }
            assert!(Instant::now() < deadline, "no {text:?} in: {log}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    fn address(&self) -> String {
        let line = self.line("listening on ");
        let rest = line.split("listening on ").nth(1).unwrap();
        rest.split(',').next().unwrap().to_string()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn a_second_server_waits_for_the_first() {
    let data = tempfile::tempdir().unwrap();
    let database = data.path().join("preci.db");
    drop(open_sqlite(&database).unwrap());
    let first = lock_sqlite(&database, Duration::ZERO).unwrap();
    let second = Running::start(&mut binary(data.path()));
    second.line("another preci-server is using this database");
    assert!(!second.log.lock().unwrap().contains("Open "));
    drop(first);
    second.line("to finish setup");
}

#[test]
fn reset_setup_prints_a_working_link_while_the_server_runs() {
    let data = tempfile::tempdir().unwrap();
    let none = binary(data.path()).arg("--reset-setup").output().unwrap();
    assert!(!none.status.success(), "there is no server here yet");
    assert!(!data.path().join("preci.db").exists());

    let server = Running::start(&mut binary(data.path()));
    server.line("to finish setup");
    let store = open_sqlite(&data.path().join("preci.db")).unwrap();
    settings::finish_setup(store.as_ref()).unwrap();
    settings::set(store.as_ref(), "scim_token_hash", "x").unwrap();
    let output = binary(data.path())
        .args(["--reset-setup", "--public-url", "https://preci.acme.test"])
        .output()
        .unwrap();
    let printed = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    let token = printed
        .strip_prefix("Open https://preci.acme.test/setup?token=")
        .and_then(|rest| rest.split_once(" to finish setup"))
        .expect(&printed)
        .0;
    assert!(!settings::setup_finished(store.as_ref()).unwrap());
    let stored = settings::get(store.as_ref(), "setup_token_hash").unwrap();
    assert_eq!(stored, Some(preci_server::auth::hash_secret(token)));

    assert!(printed.contains("SCIM is now off"), "{printed}");
    assert!(printed.contains("create a new SCIM token"), "{printed}");
    assert!(!preci_server::scim::has_token(store.as_ref()).unwrap());
    let again = binary(data.path()).arg("--reset-setup").output().unwrap();
    let printed = String::from_utf8(again.stdout).unwrap();
    assert!(!printed.contains("SCIM"), "it was off already: {printed}");
}

/// The exit test moves the clock of a debug build past the hosted fallback.
#[cfg(debug_assertions)]
#[test]
fn a_test_can_move_the_clock_of_a_debug_build() {
    let real = || {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        i64::try_from(since.unwrap().as_secs()).unwrap()
    };
    let data = tempfile::tempdir().unwrap();
    let ahead = data.path().join("ahead");
    std::fs::write(&ahead, "100000").unwrap();
    let mut command = binary(data.path());
    let server = Running::start(command.env("PRECI_TEST_CLOCK_FILE", &ahead));
    server.line("to finish setup");
    let store = open_sqlite(&data.path().join("preci.db")).unwrap();
    // The server always has a sweep waiting, at a time it took from its clock.
    let next_sweep_is_after = |time: i64| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let rows = store
                .query("SELECT not_before FROM jobs WHERE state = 'pending'", &[])
                .unwrap();
            let next = rows.first().map(|row| row.int("not_before").unwrap());
            if next.is_some_and(|next| next > time) {
                return;
            }
            assert!(Instant::now() < deadline, "{next:?} isn't after {time}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    next_sweep_is_after(real() + 100_000);
    std::fs::write(&ahead, "200000").unwrap();
    next_sweep_is_after(real() + 200_000);
}

#[test]
fn a_public_http_address_is_warned_about() {
    let data = tempfile::tempdir().unwrap();
    let mut command = binary(data.path());
    let server = Running::start(command.env("PRECI_PUBLIC_URL", "http://preci.acme.test"));
    server.line("to finish setup");
    assert!(server.line("WARN").contains("is plain http"));

    let exposed = |url: &str| settings::Urls::new(url).unwrap().is_exposed();
    assert!(exposed("http://10.0.0.5:8787"));
    for fine in [
        "https://preci.acme.test",
        "http://localhost:8787",
        "http://127.0.0.1",
        "http://[::1]:8787",
    ] {
        assert!(!exposed(fine), "{fine}");
    }
}

#[test]
fn an_error_that_says_what_to_do_gets_no_second_advice() {
    let data = tempfile::tempdir().unwrap();
    let store = open_sqlite(&data.path().join("preci.db")).unwrap();
    store
        .exec(
            "UPDATE settings SET value = '999' WHERE key = 'schema_version'",
            &[],
        )
        .unwrap();
    let output = binary(data.path()).output().unwrap();
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(
        text.trim_end().ends_with("Run the newer version."),
        "{text}"
    );
}

/// What `docker stop` does. Windows has no such signal; there the test above covers the same code.
#[cfg(unix)]
#[test]
fn sigterm_stops_the_server_although_a_client_hangs() {
    let data = tempfile::tempdir().unwrap();
    let mut server = Running::start(&mut binary(data.path()));
    let address = server.address();
    let _half = half_a_request(&address);
    assert!(healthz(&address).starts_with("HTTP/1.1 200"));
    let asked = Instant::now();
    let pid = server.process.id().to_string();
    assert!(Command::new("kill").arg(&pid).status().unwrap().success());
    let status = loop {
        if let Some(status) = server.process.try_wait().unwrap() {
            break status;
        }
        assert!(asked.elapsed() < Duration::from_secs(9), "still running");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");

    // A second signal doesn't wait at all.
    let mut server = Running::start(&mut binary(data.path()));
    let address = server.address();
    let _half = half_a_request(&address);
    assert!(healthz(&address).starts_with("HTTP/1.1 200"));
    let pid = server.process.id().to_string();
    Command::new("kill").arg(&pid).status().unwrap();
    server.line("stopping");
    let asked = Instant::now();
    Command::new("kill").arg(&pid).status().unwrap();
    assert_eq!(server.process.wait().unwrap().code(), Some(130));
    assert!(asked.elapsed() < Duration::from_secs(3));
}
