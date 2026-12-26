<!-- fixture: gh-workflow -->
<!-- server: stub -->

# Run your own server

You need this only if a pull request must show a **signed** result that nobody can write by hand. For shared checks, hooks
and lower CI cost you need [no server](team.md).

This takes you from nothing to a pull request that `preci/verified` turns green. You host one
server, keep your org's checks in one git repo, and GitHub posts the result on each pull request.

The order is:

1. Start the server.
2. Finish the setup pages.
3. Create the policy repo and release the first policy.
4. Add one repo at stage `report`.
5. Move its hosted workflows to on-demand.
6. Require the `preci/verified` check.
7. Move to `enforce`.

## What `preci/verified` proves

Read this before you rely on it.

| Level | How a local pass reaches the PR | What it proves |
|---|---|---|
| `verified` (org server) | The CLI signs an attestation, the server verifies it, and the server's GitHub App posts the `preci/verified` check run. That check is required, with the App pinned as its expected source. | Who claimed which result, for which commit and tree, under which approved config. **It doesn't prove** the run was honest on a machine the developer controls, and it isn't SLSA Build L2. The docs say this plainly. |

See [What verified doesn't prove](#what-verified-doesnt-prove).

## You need

- A machine for the server, with Docker and Compose.
- An address for it that developers can open, with HTTPS. GitHub must reach `/webhooks/github`.
- A sign-in provider that speaks OpenID Connect and puts an email address in the ID token.
- A GitHub organization that you administer, and the `gh` command, logged in.
- `preci` on each developer's `PATH`, and git 2.30 or newer.

## 1. Start the server

From a checkout of the preci repo:

```sh
docker compose -f deploy/docker-compose.yml up -d
```

The server listens on `http://localhost:8787` and keeps its data in a named volume. It binds to
`127.0.0.1`, so put a reverse proxy with TLS in front of it and set `PRECI_PUBLIC_URL` to the
address people type. The setup link is in the log:

```sh
docker compose -f deploy/docker-compose.yml logs
```

To check that it is up:

<!-- run contains="ok" -->
```sh
curl -fsS "$PRECI_SERVER/healthz"
```

`$PRECI_SERVER` stands for your server's address, such as `https://preci.example.com`.

### Settings

| Variable | What it does |
|---|---|
| `PRECI_LISTEN` | Address to listen on. Default `127.0.0.1:8787`. |
| `PRECI_DATA` | Folder for the server's data. |
| `PRECI_PUBLIC_URL` | The address people and GitHub use. Defaults to the listen address. |
| `PRECI_DATABASE_URL` | Use Postgres instead of SQLite: `postgres://user:password@host:5432/database`. |
| `PRECI_GITHUB_URL`, `PRECI_GITHUB_API_URL` | For GitHub Enterprise Server. |

`preci-server --help` prints the same list.

Not on GitHub.com with Docker? See [GitLab](gitlab.md), [Bitbucket Cloud](bitbucket.md),
[GitHub Enterprise Server](github-enterprise.md) and [Kubernetes](kubernetes.md). To run slow checks
on another computer, see [build hosts](../build-hosts.md).

### Postgres

The compose profile `postgres` adds a Postgres server, with a password it creates on first start.
For a database of your own:

- Its encoding must be **UTF8**. With another one the server does not start, and prints the
  `createdb` command that makes a database it can use.
- The connection uses TLS and checks the certificate. For a database on a private network without
  TLS, add `?sslmode=disable` to the URL.

### Limit requests at the proxy

The login and session endpoints have **no rate limit of their own**. Anyone who can reach the
server can create device-code rows and make the server fetch your provider's discovery document.
Set a limit in your reverse proxy for `/api/v1/login/`, `/api/v1/session`, `/auth/` and `/login/`.

### Private networks

GitHub has to reach `https://<your server>/webhooks/github`. If your server is on a private
network, expose only that path through a proxy or a relay, and set the webhook URL in the GitHub
App's settings to it. GitHub does not send a failed delivery again. The server looks at open pull
requests again every 5 minutes, which covers missed events.

## 2. Finish the setup pages

Open the link from the log. It works until setup is finished, and each restart before that prints a
new one. The pages ask for, in order:

After the first admin signed in, the link alone no longer changes the sign-in provider, the GitHub
App or the signing keys. Go on in the browser where that admin is signed in.

1. **Sign-in provider:** issuer, client ID, client secret, and the email address of the first admin.
   At your provider, register the redirect URI `https://<your server>/auth/callback`. Admin rights
   are checked at each sign-in: the provider must say the address is verified and it must equal the
   admin address you gave.
2. **GitHub App:** the page sends a manifest to GitHub, which creates the App with the permissions
   it needs. Install the App on your organization, on the repos preci covers.
3. **Policy repo:** the page shows the `preci policy init` command and waits for the first release.
4. **Developers:** the page shows the `preci login` command to send them.

## 3. Create the policy repo

The policy repo holds the checks, and its release workflow signs them. The signing key lives in a
secret of that repo, not on the server. So a server that was broken into can't publish its own
policy.

<!-- run contains="gh repo create acme/policy" -->
```sh
preci policy init acme/policy --server "$PRECI_SERVER" --no-create
```

With `--no-create`, preci writes the files and prints the `gh` commands for you to run. Without it,
preci creates the repo, limits the `release` environment to `main` and stores a new signing key.
It prints the public key.

1. Add the public key to the server: `preci-server admin signing-keys add <the ed25519:… line>`,
   as an [admin command](#admin-commands).
2. Add the `org:` block that preci printed to each repo's `.preci.yml`, by pull request.
3. In the policy repo, require a pull request, a code-owner review and the `check` status check on
   `main`. Until then anyone with write access can change the policy.

Edit `org.yml` to name your checks. Then look for mistakes:

<!-- run contains="no problems" -->
```sh
preci policy check policy
```

Release it with `gh workflow run release.yml --repo acme/policy`. The workflow runs
`preci policy release` with the key from the secret. A release is valid for 30 days and the
workflow signs it again every week. The [policy file reference](../reference/policy-files.md) lists
every key.

## 4. Add one repo at stage `report`

In `org.yml`, set `stage: report`. Results are labelled and nothing is blocked. Pick one repo and
add to its `.preci.yml`:

```yaml
org:
  server: "https://preci.example.com"
  bundle_keys:
    - "ed25519:<the public key preci printed>"
```

Each developer then connects their computer and tries a run:

```sh
preci login
preci run
```

`preci login` shows the fingerprints of the bundle keys. A computer without a browser uses
`preci login --device-code`. A build host uses `preci login --enroll-token <token>`, with a token
an admin creates for it.

The first time the org's commands arrive, a person has to approve them. In Claude Code they are
[asked in the session](../agents/saying-yes.md). Everywhere else they run this in a terminal:

```sh
preci approve policy
```

A login lasts 30 days. Then `preci login` again.

## 5. Move hosted workflows to on-demand

Hosted workflows start on every push to a pull request, before any local result exists. The server
starts them instead, so change each workflow that a local check stands in for. The
[migration guide](../../templates/migration/README.md) has a before and after. Check your files:

<!-- run exit=1 contains="still runs on every push to a PR" -->
```sh
preci policy workflows
```

Ask for a `hosted` list that matches the files, and paste it into `.preci.yml`:

<!-- run contains="ci.yml/build" -->
```sh
preci policy workflows --fix-list
```

Then make each check say which job it stands in for, such as `replaces: ["ci.yml/build"]`. A job
that uses `uses:` steps is covered only by a `replaces` that a person writes.

Now developers run `preci verify`. It runs the approved checks on a clean copy of the commit, signs
the result and sends it. In an org repo at stage `report` or `enforce`, the push hooks do this for
you.

The clean copy has no build output of your working copy. A check that compiles, such as a Rust
build, starts from nothing there, so it takes longer than in your own folder.

### What `setup` may do

A clean copy of the commit has no installed packages. List the commands that install them under
`setup`, in `.preci.yml` or in the policy:

```yaml
setup:
  - [npm, ci]
```

- **Let `setup` install, and let checks build.** Before each verified run preci removes every file
  that is not in the commit, ignored ones too. Only package folders that `setup` made stay: `node_modules`, `.venv`,
  `venv`, `vendor`, `.bundle` and `bower_components`. Build output such as Rust's `target` does not
  stay, so those builds start cold.
- **A signed run installs again for every commit with other files**, in an empty copy, because nothing
  says for certain which files `setup` reads. The same commit can be verified again without a second
  `setup`, unless a check changed a package folder or `setup` made files outside of them. The
  download caches of npm, pip and the like stay in use, so most of it is unpacking.
- **`preci verify --no-submit` signs nothing, so it can skip more.** It keeps the packages until a
  lockfile, a manifest such as `package.json`, a tool version or the `setup` commands change. To let it
  skip `setup` too, name what that reads. This goes in the policy repo, in the file that has
  the `setup` commands or one below it. `.preci.yml` can't set it:

  ```yaml
  setup:
    - [npm, ci]
  setup_inputs: ["package-lock.json", "package.json", ".npmrc", "patches/**"]
  ```

  `setup` is then skipped there while those files are the same. A file missing from the list can hide
  that a commit is broken, so list everything the commands read. If a lower file or `.preci.yml` adds a
  `setup` command of its own, the list is not used.
- **Submodules need a command too**, such as `[git, submodule, update, --init, --recursive]`.
  Without it a check sees an empty folder.

`preci verify --fresh` starts over with a new copy.

`preci verify` asks the remote where your branch left the default branch, so that the test guard
sees all of your changes. In a shallow clone it can't tell and signs nothing: run
`git fetch --unshallow` once.

A hosted job that names a `toolchain` is covered only by checks that ran with those versions. preci
asks for them in each check's folder. It can't see a version that the command itself chooses, as
`nvm exec 18 npm test` does.

## 6. Require `preci/verified`

In the repo's settings, add a ruleset for your default branch:

- Require a pull request.
- Require the status check `preci/verified`, and set its **expected source to the preci App**.
  Without that, anyone who can post a check of that name can turn it green.
- Stop requiring the hosted PR jobs.

Two settings of GitHub's need care:

- **Don't add a merge queue.** GitHub waits for `preci/verified` on the queue's own commit, and preci
  doesn't report there, so each pull request leaves the queue unmerged.
- **"Require approval of the most recent reviewable push"** is worth turning on. preci counts an
  owner's review of the newest commit even if that owner pushed it to someone else's pull request.
  This setting asks for another person.

Admins who can bypass
the ruleset can bypass the check.

When a verified result covers every job, no hosted job runs. When none arrives within the window
(`fallback_after_minutes`, 15 by default), the server starts hosted CI. It also re-runs some
verified pull requests on hosted CI to compare (`spot_check_percent`, 10 by default).

## 7. Move to `enforce`

At stage `report`, compare `preci/verified` with hosted CI until they agree. Then set
`stage: enforce` in `org.yml`, or in one team's or repo's file, and release. Now a pull request
needs a compliant result. A local edit of a check shows as `modified` and can't turn the check
green. Change checks with `preci propose`.

### What needs a code owner

These hold the check until a CODEOWNER approves with a review or the `preci-override` label. A
CODEOWNER can't use the label on their own pull request.

- **A deleted test, or a change to a protected file.** The server reads the pull request's file list
  itself, so this holds without any local result.
- **More than 300 changed files.** GitHub's list ends there, so the server can't know the rest. Any
  owner of the whole repo can approve.
- **A change to CI:** the hosted workflow, a reusable workflow it calls, or an action under
  `.github/actions`, compared with the default branch as it is now. For actions in other folders, add
  the folder to `protected`.
- **A pull request from a fork that was picked for a spot check.** The server can't start hosted CI
  for a fork.

Other findings need the content of the tests: skipped tests, removed assertions and a lower test
count. Only a submitted result reports them. If hosted CI alone checked a commit, the check's summary
says that these weren't looked at.

A team in CODEOWNERS counts only if it is visible and has write access to the repo itself, as on
GitHub. A repo without a CODEOWNERS file has nobody who can approve, so add one before you enforce.

### "Update this branch"

A pull request is judged by the `.preci.yml` on the default branch as it is now. If that file changed
after the branch left, `preci verify` and `preci/verified` ask for an update:

```sh
git fetch origin HEAD && git merge FETCH_HEAD
```

This matters for long-lived branches. A change of only the `org` block, such as a new key, needs no
update. New checks in the org's own policy don't either; those need a new `preci verify`.

## Admin commands

An admin runs these on the server's own machine. Whoever can read the server's data may run them, so
they have no web page and no network address. With Docker Compose:

```sh
docker compose -f deploy/docker-compose.yml exec server preci-server admin devices list
```

With the `postgres` profile, the command needs the database's address too:

```sh
docker compose -f deploy/docker-compose.yml exec server sh -c \
  'PRECI_DATABASE_URL="postgres://preci:$(cat /secrets/password)@postgres:5432/preci?sslmode=disable" exec preci-server admin "$@"' \
  sh devices list
```

On [Kubernetes](kubernetes.md), use `kubectl exec -it statefulset/preci -- preci-server admin devices list`.
If you run the binary yourself, give it the same `PRECI_DATA`, `PRECI_DATABASE_URL` and
`PRECI_PUBLIC_URL` as the server. It can run while the server does.

| Command (after `preci-server admin`) | What it does |
|---|---|
| `devices list`, `devices revoke <id>`, `devices restore <id>` | See the computers that are logged in, take one out for good, or lift a suspension. |
| `signing-keys list`, `signing-keys add <key>`, `signing-keys revoke <key>` | The keys whose signed policy the server accepts. |
| `hosts list`, `hosts token`, `hosts assign <id> --repo <repo>` | [Build hosts](../build-hosts.md). |
| `scim-token` | Make the token for SCIM. It is shown once. |
| `sign-in --issuer <url> --client-id <id> --admin-email <email>` | Replace the sign-in provider. |
| `gitlab --url <url>`, `bitbucket --workspace <name>` | Connect [GitLab](gitlab.md) or [Bitbucket](bitbucket.md), or replace their secrets. |
| `model-key anthropic --address <url>`, `model-key openai --address <url>` | Save the [model key](#give-evals-a-model-key). |

A secret is typed at a prompt or read from a file (`--client-secret-file`, `--token-file` and the
like). It is never an argument, and the server never shows it again.

## Running it

### Backups

Back up the server's data. With SQLite, that is `preci.db` in `PRECI_DATA`: stop the server or use
`sqlite3 preci.db ".backup copy.db"`. With Postgres, use `pg_dump`. The database holds the GitHub
App's private key, the webhook secret and your provider's client secret in clear, so protect the
backup like a secret.

### Rotating the bundle signing key

1. Make a new key. preci prints its public half:

   ```sh
   preci policy key acme/policy --server https://preci.example.com
   ```

2. Add the new public key to `bundle_keys` in each repo's `.preci.yml`, by pull request.
3. Add it to the server with `preci-server admin signing-keys add`, then release the policy again.
4. Remove the old public key from each `.preci.yml`. If the old key leaked, do this first.

A key removed from a repo's default branch stops working at once, for old branches too.

### A lost signing key

There is no other copy. Nothing needs to be recovered: follow the steps above with a new key.
Released policies stay valid until they expire, at most 30 days after release.

### Removing a device or a person

A suspension is about the person. When a spot check suspends a device, no result from any device of
that person counts, whether they enrolled it before or enroll it later, and their open pull requests
are judged again. Logging out or revoking the device doesn't end it. An admin ends it with
`preci-server admin devices restore <id>`, for all devices of that person.

A build host that logged in with an enrollment token belongs to the admin who made the token. So a
suspension of that host holds for the admin's own devices too, and the other way round.

`preci-server admin devices list` shows every computer, and
`preci-server admin devices revoke <id>` takes one out. A revoked key can't log in again. Someone
removed from your sign-in provider loses access when their device's 30 days end, so revoke devices
of people who leave.

### Remove people automatically with SCIM

SCIM lets your sign-in provider tell preci who may use it. **Nobody has tried it with a real Okta
or Entra tenant.**

1. Make a token on the server:

   ```sh
   preci-server admin scim-token
   ```

2. At your provider, set up SCIM provisioning with the base URL `https://<your server>/scim/v2` and
   that token as the bearer token.
3. **Assign yourself first.** After the provider has sent its first person, only people it lists as
   active can sign in. Use the sign-in email address as the user name.

Deactivating someone ends their sessions, devices and build hosts at once. A new token replaces the
old one, so update the provider when you make one. SCIM doesn't give admin rights, and SCIM groups
are not supported.

**People the provider never sent keep what they have.** Someone who left before you turned SCIM on
keeps their devices until they expire, at most 30 days. Run `preci-server admin devices list` once
after you turn it on: it marks the owners that SCIM doesn't list. Revoke what you don't want. Bundle signing keys that a removed admin added stay valid
until you revoke them.

If you change the sign-in provider, make a new SCIM token. `preci-server --reset-setup` turns SCIM
off.

### Quiet public repos

GitHub turns off scheduled workflows in a public repo after 60 days without activity. The weekly
release then stops, and laptops see the policy as expired after 30 days. Turn it on again with
`gh workflow enable release.yml --repo acme/policy`.

## Give evals a model key

The model proxy lets evals reach a model with a key that stays on the server, under budgets for the
whole org. It is off until you turn it on. Then `preci run` and `preci verify` send the model calls
of evals through it.

1. Turn it on in `org.yml` of the policy repo, then release the policy:

   ```yaml
   model_proxy:
     tokens_per_day: 2000000
   ```

2. Save the key on the server. The command asks for it:

   ```sh
   preci-server admin model-key anthropic --address https://api.anthropic.com
   ```

   For OpenAI, use `openai` and `https://api.openai.com/v1`.

Know these limits:

- **The server must reach the provider directly, on a public `https://` address.** An internal
  model gateway can't be used, and neither can a server that reaches the internet only through an
  HTTP proxy.
- The key is stored in the database in clear. Use a key that only preci has, with its own spending
  limit at the provider.
- A limit in dollars needs `prices`, and is an estimate: long prompts, audio and images can cost
  more than preci counts.
- With `cache_hours`, answers are stored on the server.

The [policy file reference](../reference/policy-files.md#model_proxy-in-orgyml) lists every key.
Nobody has tried the model proxy with a real provider.

## What verified doesn't prove

- The developer controls the machine, the `preci` binary and the device key. A dishonest developer
  can sign a false result. Spot checks find some of that, and when a device's results disagree with
  them, no result of its owner counts until an admin restores it.
- It isn't SLSA Build L2.
- **Merge queues don't work with `preci/verified`.** A merge queue creates a new commit that no
  local result can cover, and preci doesn't report on it. Don't combine the two.
- Two green pull requests can still break the default branch together. Require branches to be up to
  date before merging if that matters to you.
- Without a ruleset that pins the App, the check is advisory.
- Pull requests from forks are never dispatched. A maintainer checks the pull request out and runs
  `preci verify`. If that one is picked for a spot check, a code owner approves it.
- Commands in your own working copy, and code that approved commands call, run with your
  permissions. See [SECURITY.md](../../SECURITY.md).

The server gets hashes, outcomes, durations, tool versions and fingerprints, not whole logs or
source files. It also gets the digest of each verified run: the summary preci prints, at most 1600
characters. For a failure that has the test's name and the start of its message, such as
`AssertionError: assert {'card': '4711'} == {'card': '4712'}`, so test data can be in it. Whoever
has the server's database can read it. Of a lint check the server gets the rule and the place, never
the words of the linter. The server keeps it with the result, with no time limit, and
it is in your backups.

A [build host](../build-hosts.md#what-the-host-sends-and-keeps) also sends up to 20 failures of a job,
each with its file, line and first message, but no lines of code and no log. Of a lint check there is
no message. The server deletes these,
and the digest of that job, 30 days after the job finished.

## Next

- [Policy files](../reference/policy-files.md): every key of the central repo
- [Build hosts](../build-hosts.md): let another computer run checks
- [Kubernetes](kubernetes.md), [GitHub Enterprise Server](github-enterprise.md), [GitLab](gitlab.md), [Bitbucket Cloud](bitbucket.md)
