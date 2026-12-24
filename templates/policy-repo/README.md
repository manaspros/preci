# preci policy for your-org

The checks that every repo of your-org inherits. A change here is a pull request like any other.
After it is merged, the `release` workflow signs the policy and sends it to
https://preci.example.com. Laptops get it on their next run.

| File | Applies to |
|---|---|
| `org.yml` | every repo |
| `teams/<name>.yml` | the repos that the file lists |
| `repos/<name>.yml` | the repo `your-org/<name>` on github.com |
| `repos/<host>/<owner>/<name>.yml` | a repo on another host, such as `repos/gitlab.com/your-org/app.yml` |
| `quarantine.yml` | flaky tests that may fail for a while |
| `CODEOWNERS` | who has to approve a change to each file |

A repo that is listed without a host is on github.com. For another one, write the host as well:
`gitlab.com/your-org/app`. `preci policy check` prints the full names.

Team and repo files can add checks and make them stricter. They can change a field of an org check
only if `org.yml` lists it under `overridable`. That goes for `eval`, `host` and `when` too. Two
changes of an eval are always allowed, because they are stricter: a lower `budget` and
`on_inconclusive: fail`.

`org.yml` doesn't say which repos belong to a team, so a team file can name any repo and add checks
and setup commands to it. The `allow` list in `org.yml` still limits the commands.
`preci policy check` lists the repos each team file reaches: look at that list in the review. A team
that approves its own file alone, through a line in `CODEOWNERS`, can reach the repos of others.

## Before you rely on it

1. Put your own teams in `CODEOWNERS`.
2. In this repo's settings, add a ruleset for `main` that requires a pull request, a review from
   code owners and the `check` status check. Until then, anyone with write access can change the
   policy for everyone, and each release shows a warning.
3. Keep the `release` environment limited to the branch `main` alone. Otherwise a workflow on
   another branch or tag can read the signing key.
4. Move `stage` in `org.yml` from `draft` to `report`, and to `enforce` when the results look right.

## Change a check

Edit the file, then:

```sh
preci policy check
preci propose
```

To undo a change, revert its pull request. The old policy is released again as a new version.

## Excuse a flaky test

A test in `quarantine.yml` may fail without failing its check. In this repo, run:

```sh
preci quarantine add "auth › rejects expired token" --check test --repo your-org/example --days 14 --reason "Depends on the clock"
preci propose
```

It counts after the pull request is merged and released, and ends by itself after 30 days at most.
A repo can't excuse its own tests.

## The signing key

`PRECI_BUNDLE_KEY` is a secret of the `release` environment. No other copy exists. Each repo lists
the public key in its `.preci.yml`, so a server that was broken into can't publish its own policy.

If the key leaked, do this first:

- Revoke the old key: run `preci-server admin signing-keys revoke <old public key>` on the server.
  From then on the server ignores every policy that only this key signed, and goes back to the
  newest one that another key signed.
- Remove the old public key from each repo's `.preci.yml`.
- If someone published a policy with the leaked key, raise `PRECI_VERSION_BASE` in
  `.github/workflows/release.yml` so that your next version is above theirs. Laptops that saw their
  version don't accept a lower one.

To replace a lost or leaked key:

1. Make a new one. This prints the new public key:

   ```sh
   preci policy key your-org/policy --server https://preci.example.com
   ```

2. Add the new public key to `bundle_keys` in each repo's `.preci.yml`, by pull request.
3. Run `preci-server admin signing-keys add <new public key>` on the server, then release:
   `gh workflow run release.yml --repo your-org/policy`.
4. If it is still there, remove the old public key from each `.preci.yml`, and run
   `preci-server admin signing-keys revoke <old public key>` on the server.

## Weekly releases

A signed policy lasts 30 days, and the workflow signs it again every week. GitHub turns off
scheduled workflows in public repos after 60 days without activity. If that happens, run
`gh workflow enable release.yml --repo your-org/policy`.
