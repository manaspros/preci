# Shared checks of your-org

Repos use these checks with one line in their `.preci.yml`:

```yaml
shared: your-org/policy
```

`preci add shared your-org/policy` writes it. There is no server: each computer reads the default
branch of this repo with its own git access, at most every few minutes. So a change counts once it
is merged here.

| File | Applies to |
|---|---|
| `org.yml` | every repo that uses this one |
| `teams/<name>.yml` | the repos that the file lists under `repos` |
| `repos/<name>.yml` | the repo `your-org/<name>` on github.com |
| `repos/<host>/<owner>/<name>.yml` | a repo on another host |
| `quarantine.yml` | flaky tests that may fail for a while |

A repo can add checks and make these stricter. It can change a field of a check here only if the
check lists it under `overridable`, and it can't turn a check of these files off.

## Before others rely on it

These commands run on the computers of everyone who uses this repo. In its settings, add a ruleset
for the default branch that requires a pull request and a review.

## Change a check

Edit the file, then:

```sh
preci policy check
preci propose
```

`preci propose` opens the pull request with your own `gh`, from a fork if you can't push here.

## Turn a check off

```yaml
disabled:
  - check: e2e
    reason: "The test account is locked"
```

It stays off in every repo, also when a repo brings a check of that name, until a merged change
removes the entry.
