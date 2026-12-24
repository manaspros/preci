# GitLab

Your org server can post its results on merge requests. Local checks and the git hook need nothing from this page: they
work with GitLab as they are.

Read these three points before you start.

- **Anyone with the Developer role can turn `preci/verified` green.** It is a commit status on
  GitLab, and GitLab can't be told that only your server's status counts. Use it to save CI time, not to stop a determined teammate.
- **Blocking a merge needs no paid plan.** Turn on "Pipelines must succeed", which Free, Premium
  and Ultimate all have.
- **Nobody has run preci against a real GitLab.** It was tested against a stand-in that follows
  GitLab's documentation and source. Try one project first.

First [run the org server](org-self-host.md) and finish its sign-in provider step, so that you can
sign in as an admin. The server's setup pages also set up a GitHub App and a policy repo. The
policy repo template and its release workflow are made for GitHub.

## What you need

- GitLab 19.0 or later. Older versions can't sign their webhooks, so the server refuses them.
- An access token with the `api` scope, of a user who is at least a Developer in your projects.
- The address of your preci server, reachable from GitLab.

A GitLab that is installed in a folder of another site, such as `https://example.com/gitlab`, is
not supported, and neither is one on a port of its own, such as `https://example.com:8443`. A server on `http://` is accepted, but then the token is sent unencrypted.

## 1. Add the webhook in GitLab

In your project or group, add a webhook:

- **URL:** `https://<your preci server>/webhooks/gitlab`
- **Signing token:** select **Generate signing token** and copy it. It starts with `whsec_`. The
  older "secret token" is not enough.
- **Triggers:** push events, merge request events and pipeline events.

## 2. Connect GitLab to the server

On the server's own machine ([how to run admin commands](org-self-host.md#admin-commands)):

```sh
preci-server admin gitlab --url https://gitlab.com
```

It asks for the access token and the signing token; you can also give them as files with
`--token-file` and `--signing-token-file`. The server tries the token before it saves anything, and
otherwise says what is wrong. One server connects to one GitLab. The token and the signing token are
stored in the server's database in clear, so protect the database and its backups.

## 3. Add your repos

Add the `org:` block that `preci policy init` printed to each project's `.preci.yml`, the same
block as for GitHub. Then each developer runs `preci login` and `preci run`.

In the policy repo, write GitLab projects with their host, such as
`gitlab.com/acme/platform/app`. Team lists and `quarantine.yml` take the full name. A project's own
policy file is `repos/gitlab.com/acme/platform/app.yml`. See the
[policy file reference](../reference/policy-files.md).

## 4. Hosted CI jobs

If a check stands in for a CI job, list it under `hosted` with an id such as
`.gitlab-ci.yml/test`, and the job's name as GitLab shows it. When no local result arrives in time
(15 minutes by default), the server starts a pipeline on the branch with the variable
`PRECI_LEGS`. That pipeline has the source `api`, so your job rules must let it run.

## 5. Require the result

In the project's settings, under merge requests, turn on **Pipelines must succeed**. Then move to
`stage: enforce` in the policy, as in the [self-hosting guide](org-self-host.md).

## Overrides

A test-guard finding holds the check until an owner from `CODEOWNERS` approves the merge request,
or adds the `preci-override` label:

```sh
glab mr update --label preci-override
```

preci reads `CODEOWNERS`, `docs/CODEOWNERS` or `.gitlab/CODEOWNERS` from the target branch, with
GitLab's sections and nested groups. Every section that matches a file must approve, also a section
GitLab calls optional.

## What is different from GitHub

- A merge request from a fork gets no status.
- A project that sets its own CI file path still uses `.gitlab-ci.yml/<job>` as hosted ids.
- A project can limit who may set pipeline variables. The server can't start hosted jobs then.
- A newer pipeline that has no preci status can decide the merge until its webhook arrives.
- Some error messages say "GitHub" although they mean GitLab.

## Next

[Run your own server](org-self-host.md), from the start to the first green pull request
