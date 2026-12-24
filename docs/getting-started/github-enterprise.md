# GitHub Enterprise Server

Your org server can post its results on pull requests of your own GitHub Enterprise Server. This page has only what is
different from github.com.

**Nobody has run preci against a real GitHub Enterprise Server.** It was tested against a stand-in.
Try one repo first, and check the point about the bot's login below.

The [self-hosting guide](org-self-host.md) is the setup. Only the steps below differ.

## 1. Set both addresses

Set these before the server starts:

```sh
export PRECI_GITHUB_URL=https://github.example.com
export PRECI_GITHUB_API_URL=https://github.example.com/api/v3
```

Set both. With only the API address, the setup page sends you to github.com to register the app,
and the server looks up no repo at all.

With Docker Compose, export them and then run
`docker compose -f deploy/docker-compose.yml up -d`. With the
[Helm chart](kubernetes.md), set `github.url` and `github.apiUrl`. A GitHub on a port of
its own, such as `https://github.example.com:8443`, is not supported.

The server host must be able to reach your GitHub, and your GitHub must reach
`https://<your preci server>/webhooks/github`.

## 2. Name the repos with their host

In the policy repo, write your repos with the host: `github.example.com/acme/app`. A name without a
host means github.com. A repo's own policy file is
`repos/github.example.com/acme/app.yml`. `org.yml` applies to every repo.

A server whose host name has no dot can't be written as `host/owner/name`.

## 3. The bot's login

On GitHub Enterprise Server 3.19 and 3.20, starting a workflow does not return the run's id. The
server then finds the run by who started it, and expects `<app slug>[bot]`. If your server names it
differently, the check says after three starts which login it saw, and asks an admin to act. Also
check that nobody renamed the GitHub App after it was registered.

Each such start can take up to about 60 seconds.

## Next

[Run your own server](org-self-host.md), from the start to the first green pull request
