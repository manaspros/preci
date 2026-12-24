# Bitbucket Cloud

Your org server can post its results on pull requests. Local checks and the git hook need nothing from this page: they work
with Bitbucket as they are.

Read these points before you start.

- **Blocking a merge needs Bitbucket Premium.** Without it, an unmet merge check only warns.
- **Anyone who can post a build status can turn `preci/verified` green.** Bitbucket can't be told
  that only your server's status counts.
- **Groups in `CODEOWNERS` can't approve.** Bitbucket has no API to list a group's members, so
  only people named one by one can approve an override.
- **Files can't be compared.** Bitbucket gives no tree hash for a commit. The server requires the
  signed commit to be exactly the head of the pull request, and says in the check that it could
  not compare the files.
- **Nobody has run preci against a real Bitbucket workspace.** It was tested against a stand-in
  that follows Atlassian's documentation. Try one repo first.

First [run the org server](org-self-host.md) and finish its sign-in provider step, so that you can
sign in as an admin. The server's setup pages also set up a GitHub App and a policy repo. The
policy repo template and its release workflow are made for GitHub.

Bitbucket Data Center is not supported.

## What you need

- A workspace access token with `repository:admin` (to see who may write), `pullrequest` and
  `pipeline:write`.
- A webhook secret that you make up.
- The address of your preci server, reachable from Bitbucket.

## 1. Add the webhook in Bitbucket

In the repository's settings, add a webhook:

- **URL:** `https://<your preci server>/webhooks/bitbucket`
- **Secret:** the one you made up.
- **Triggers:** repository push, pull request events and build status events.

## 2. Connect the workspace to the server

On the server's own machine ([how to run admin commands](org-self-host.md#admin-commands)):

```sh
preci-server admin bitbucket --workspace acme
```

It asks for the access token and the webhook secret; you can also give them as files with
`--token-file` and `--webhook-secret-file`. The server does not try the token at this step, so check
the first pull request. One server connects to one workspace. The token and secret are stored in the
server's database in clear, so protect the database and its backups.

## 3. Add your repos

Add the `org:` block that `preci policy init` printed to each repo's `.preci.yml`. Then each
developer runs `preci login` and `preci run`. In the policy repo, write these repos with their
host, such as `bitbucket.org/acme/app`. See the
[policy file reference](../reference/policy-files.md).

## 4. Hosted CI

Add a custom pipeline named `preci` to `bitbucket-pipelines.yml`. When no local result arrives in
time (15 minutes by default), the server starts it on the branch with the variable `PRECI_LEGS`.
List the jobs a check stands in for under `hosted`, with ids such as
`bitbucket-pipelines.yml/test`, and the step's name.

## 5. Require the result

In the repository's branch restrictions, require a passed build before merging. Only Premium
enforces it. Then move to `stage: enforce` in the policy, as in the
[self-hosting guide](org-self-host.md).

## Overrides

A test-guard finding holds the check until a person named in `.bitbucket/CODEOWNERS` approves the
pull request. Name people by their account UUID, because Bitbucket nicknames are not unique. There
is no label and no command for an override.

An approval counts only for the newest commit of the pull request. Bitbucket keeps showing old
approvals after a push unless Premium resets them; preci ignores them.

## Other differences

- A pull request whose fork was deleted, or can't be read, fails with a message that says so.
- Some error messages say "GitHub" although they mean Bitbucket.

## Next

[Run your own server](org-self-host.md), from the start to the first green pull request
