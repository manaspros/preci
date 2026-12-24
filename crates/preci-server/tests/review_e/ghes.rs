//! Review E, included from `tests/ghes.rs` for its world.

use super::*;

/// GitLab and GitHub Enterprise Server both number their runs from 1, so a server that knows both
/// has the same number twice.
#[test]
fn e_a_run_number_of_another_forge_does_not_hide_ours() {
    let w = ghes("3.19");
    let found = w.dispatch_slowly(|| {
        let ours = w.gh.dispatched(REPO)[0].id;
        w.app
            .store
            .exec(
                "INSERT INTO hosted_runs (dispatch_key, repo, sha, workflow, legs, why, run_id, created_at) \
                 VALUES ('x', 'gitlab.example.com/other/thing', $1, '.gitlab-ci.yml', '[]', 'uncovered', $2, $3)",
                &vals!["1".repeat(40), i64::try_from(ours).unwrap(), START],
            )
            .unwrap();
    });
    assert_eq!(found.ok(), Some(w.gh.dispatched(REPO)[0].id));
}
