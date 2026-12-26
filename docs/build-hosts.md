# Build hosts

**A build host runs the repo's code as its own user. It is not a sandbox.** A check on a host can
read every file, login and key that user can, the host's own key included. Use a machine, or at
least an account, that has no other secrets.

A build host is a computer of your org that runs checks a laptop should not, such as a slow
integration test or a test for another operating system. It takes names of checks from the
server's queue, never commands. The commands come from the signed policy and from `.preci.yml` on
the default branch.

**Nobody has run a build host on separate hardware for long**, through sleep or network loss. Try
it with one repo first.

## What the host needs

- `preci` and git on the `PATH`, and every tool the checks call.
- A git login that can read the repos, set up for the account that runs the host.
- A way to reach the preci server.

## 1. Make the computer a host

An admin, signed in at least once, makes a one-time enrollment token on the server's own
machine ([how to run admin commands](getting-started/org-self-host.md#admin-commands)):

```sh
preci-server admin hosts token
```

With more than one admin, add `--as <your email>`. On the host, run:

```sh
preci login https://preci.example.com --enroll-token <token>
```

Then, on the server, find the new host's id and say which repos it serves and which labels it has.
Names have their host, and labels are your own words:

```sh
preci-server admin hosts list
preci-server admin hosts assign <device id> --repo github.com/acme/app --label linux --label big
```

A person's own computer can't be turned into a host.

The token works for one hour. The host's login lasts 30 days. After that, make a new token, log in
again, and assign the new device as above, because each login is a new device.

## 2. Agree on the host

A person runs this at a terminal on the host. An agent can't:

```sh
preci host trust https://preci.example.com --repo acme
```

It shows the keys that sign your org's policy and the repos it will run checks for, then asks for a
code. Compare the keys with what your admin says. Without `--repo`, the host serves every repo of
the org's name on github.com. `--repo` can name an owner or one repo, and can be repeated.

From then on the host runs what that signed policy says, after every change too. Jobs for other
repos, and policies signed by other keys, are refused.

## 3. Run it

```sh
preci host run https://preci.example.com --jobs 2
```

It runs until you stop it with Ctrl+C, which ends the running checks. `preci host status` shows what
it does and its last job. If the repo is not at its usual address, give it with
`--remote acme/app=<url>`. A password in that address is refused.

## Which checks go to a host

`preci run` and `preci verify` send such a check to a host while the others run on your computer. If
no host gives a signed result, the check counts as failed, and preci says that nothing was run.

In the policy, a check with `where: host` runs on a build host:

```yaml
checks:
  integration:
    run: [npm, run, test:integration]
    where: host
    host:
      labels: [linux]
      queue_timeout: 15m
```

The default `queue_timeout` is 10 minutes. Evals and `where: remote` checks never run on a host.

## What the host sends and keeps

- The laptop pushes the commit to `refs/preci/host/<commit>` on the repo's own remote and deletes
  the ref afterwards. Uncommitted work is never sent. A laptop that is killed deletes its ref only at
  its next run, and the remote may keep the commit.
- The host sends the server its signed result, the digest of the run and up to 20 failures. A failure
  has the check, the test, the file and line, the first message, the line numbers in the log and a
  fingerprint. The message can quote values from your code or test data. Of a lint check the host
  sends the rule and the place, never the words of the linter. The lines of code around a
  failure and the full log stay on the host. The server gets only the run's id. On
  the host, `preci host run` prints the folder with the logs after each job.
- The server deletes the digest and the failures of a job 30 days after it finished. The signed
  result stays.
- A check gets a short list of environment variables, such as `PATH`, `HOME` and where toolchains
  are, plus `CI=true` and its own `env`. `pass_env` has no effect here. Proxy settings and `SSH_AUTH_SOCK` are not passed on. git inside a check
  reads no user or system config.
- Nothing in the `PATH` leads into the repo that you start the host in. If your home folder is itself a git repo, start
  the host in another folder, or it doesn't find the tools below it, such as those in `~/.cargo/bin`.
- Git LFS files stay pointers.
- Every job starts in a new worktree, which is deleted after it. What a check writes elsewhere, for
  example to the caches of a package manager in `HOME`, stays there for later jobs.
- preci's own git settings for the mirror are written again for every job. git talks to the remote
  with the environment that you start the host with, so your login works.
- The mirrors of the repos are never cleaned up, so they grow.

## Next

- [Run your own server](getting-started/org-self-host.md)
- [Slow checks](guides/slow-tests.md): other ways to a quick push
