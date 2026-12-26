//! What a test says when a program ended in a way that it did not expect. The exit code tells who
//! ended it when there is no output: 143 is Git Bash's `timeout` or `kill`, 0xC0000142 is Windows
//! that could not start it.

use std::io::Write;
use std::process::{ExitStatus, Output};
use std::sync::Once;
use std::time::SystemTime;

/// How the program ended, and all that it wrote.
pub fn told(out: &Output) -> String {
    let part = |name: &str, bytes: &[u8]| match bytes {
        [] => format!("{name}: nothing"),
        _ => format!("{name}:\n{}", String::from_utf8_lossy(bytes)),
    };
    format!(
        "it ended with {}\n{}\n{}",
        code_of(out.status),
        part("stdout", &out.stdout),
        part("stderr", &out.stderr)
    )
}

/// Hex as well, because the codes of Windows are known that way. On Unix `status` names the signal.
fn code_of(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code} ({code:#X})"),
        None => status.to_string(),
    }
}

/// Its stdout as JSON.
#[track_caller]
pub fn json_of(out: &Output) -> serde_json::Value {
    match serde_json::from_slice(&out.stdout) {
        Ok(json) => json,
        Err(e) => panic!("no JSON on stdout ({e}): {}", told(out)),
    }
}

/// From now on each panic of this test program is also written to `failed-tests` in the target
/// folder, with the time. The test program itself prints the output of a failed test only at its end,
/// which never comes when a time limit stops it.
pub(crate) fn keep_failures() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        // Beside `debug`, wherever cargo puts the test programs in it.
        let Some(target) = exe.ancestors().find(|dir| dir.ends_with("debug")) else {
            return;
        };
        let name = exe.file_stem().unwrap_or_default().to_string_lossy();
        let file = target.with_file_name("failed-tests").join(&*name);
        let file = file.with_extension("txt");
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            before(info);
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            let now = now.map_or(0, |since| since.as_secs());
            let thread = std::thread::current();
            let test = thread.name().unwrap_or("a thread without a name");
            let _ = std::fs::create_dir_all(file.with_file_name(""));
            let to = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file);
            // One write, so that two tests don't mix their lines.
            let _ = to.map(|mut to| to.write_all(format!("[{now}] {test}: {info}\n\n").as_bytes()));
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended_with(code: u32) -> Output {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        // Unix has the code in the second byte.
        #[cfg(unix)]
        let code = (code as i32) << 8;
        Output {
            status: ExitStatus::from_raw(code),
            stdout: Vec::new(),
            stderr: b"why".to_vec(),
        }
    }

    #[test]
    fn a_program_that_said_nothing_is_told_by_its_exit_code() {
        let said = told(&ended_with(143));
        assert_eq!(
            said,
            "it ended with exit code 143 (0x8F)\nstdout: nothing\nstderr:\nwhy"
        );
        #[cfg(windows)]
        assert!(told(&ended_with(0xC000_0142)).contains("(0xC0000142)"));
    }

    #[test]
    fn a_failure_is_on_disk_at_once() {
        keep_failures();
        let unique = format!("failure {}", std::process::id());
        let text = unique.clone();
        let test = std::thread::Builder::new().name("some_test".into());
        let test = test.spawn(move || {
            let out = ended_with(143);
            assert!(out.status.success(), "{text}: {}", told(&out));
        });
        assert!(test.unwrap().join().is_err());
        let exe = std::env::current_exe().unwrap();
        let target = exe.ancestors().find(|dir| dir.ends_with("debug")).unwrap();
        let name = exe.file_stem().unwrap();
        let file = target.with_file_name("failed-tests").join(name);
        let kept = std::fs::read_to_string(file.with_extension("txt")).unwrap();
        let kept = &kept[kept.find(&unique).expect("the failure is in the file")..];
        assert!(kept.contains("exit code 143 (0x8F)"), "{kept}");
    }
}
