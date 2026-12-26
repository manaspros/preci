//! See `stub-git` in `tests/stubs`.

use std::process::Command;

use tempfile::TempDir;

/// A git that notes its calls and lets one question fail, first on `PATH`.
pub struct FailingGit(pub TempDir);

impl FailingGit {
    /// The call with the number `at`, counted from 1, ends with `answer`: an exit code and what git
    /// says. The same question later does, too.
    pub fn new(at: usize, (code, said): (i32, &str)) -> FailingGit {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("git{}", std::env::consts::EXE_SUFFIX);
        let path = std::env::var_os("PATH").unwrap();
        let real = std::env::split_paths(&path)
            .map(|d| d.join(&name))
            .find(|p| p.is_file())
            .unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("real-git", real.to_str().unwrap());
        write("fail-with", &format!("{code}\n{said}"));
        write("fail-at", &at.to_string());
        preci_testkit::install_program(preci_stubs::git_path(), dir.path().join(&name));
        FailingGit(dir)
    }

    pub fn put_on_path(&self, cmd: &mut Command) {
        let path = std::env::var_os("PATH").unwrap();
        let folders =
            std::iter::once(self.0.path().to_path_buf()).chain(std::env::split_paths(&path));
        cmd.env("PATH", std::env::join_paths(folders).unwrap());
    }
}

// Not every test that has a failing git looks at what it was asked.
#[allow(dead_code)]
impl FailingGit {
    /// The questions so far, without the options that are for all of git.
    pub fn questions(&self) -> Vec<Vec<String>> {
        let read = |at: usize| std::fs::read(self.0.path().join(format!("call-{at}"))).ok();
        (1..).map_while(read).map(|call| question(&call)).collect()
    }
}

#[allow(dead_code)]
fn question(call: &[u8]) -> Vec<String> {
    let args: Vec<String> = serde_json::from_slice(call).unwrap();
    let mut rest = args.as_slice();
    while let Some(first) = rest.first().filter(|a| a.starts_with('-')) {
        let with_value = ["-c", "-C", "--git-dir", "--work-tree"].contains(&first.as_str());
        rest = &rest[if with_value { 2 } else { 1 }..];
    }
    rest.to_vec()
}
