<!-- fixture: node-vitest -->

# What a repo with preci looks like

You get the two files that matter, one for your computer and one for GitHub, to copy into your own
repo. The first pair is from preci's own repo, shortened. The second is for a small web app.

Three things to take over:

- **Put your checks in `.preci.yml`.** The computer that pushes runs them, each one only when its
  `paths` changed.
- **Keep one `ci.yml` for what that computer can't do,** such as the other operating systems. It
  starts for a pull request that is ready for review, and a draft starts nothing.
- **Keep one `release.yml` that checks everything again** before it publishes, because a release is
  the one thing you can't take back.

## preci's own repo

`.preci.yml`, three of its checks:

```yaml
version: 1
checks:
  format:
    kind: lint
    run: ["cargo", "fmt", "--all", "--check"]
    fix: ["cargo", "fmt", "--all"]
  clippy:
    kind: lint
    run: ["cargo", "clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"]
    depends_on: [format]
    paths: ["crates/**", "**/Cargo.toml", "Cargo.lock"]
    timeout: 20m
  website:
    kind: test
    shell: true
    run: |
      npm ci --ignore-scripts --prefix site/docs
      npm test --prefix site/docs
      npm run build --prefix site/docs
    paths: ["docs/**", "site/**", "README.md", "CONTRIBUTING.md", "SECURITY.md", "crates/**/*.rs"]
    timeout: 10m
triggers: [push]
```

`.github/workflows/ci.yml`:

```yaml
name: ci
on:
  pull_request:
    types: [opened, synchronize, reopened, ready_for_review]
  workflow_dispatch:
permissions:
  contents: read
jobs:
  test:
    if: github.event_name != 'pull_request' || !github.event.pull_request.draft
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v4
      - run: cargo test --workspace
```

The real one also runs Windows and the quick checks for a pull request from a fork, because its author
may not have preci. `release.yml` first calls `before-release.yml`, which runs `ci.yml` and tests the containers and the
editor extension, and only then builds and publishes.

## A small web app

`.preci.yml`:

```yaml
version: 1
checks:
  lint:
    kind: lint
    run: ["npm", "run", "lint"]
  test:
    kind: test
    run: ["npm", "test"]
    depends_on: [lint]
    paths: ["src/**", "tests/**", "package.json", "package-lock.json"]
  build:
    kind: build
    run: ["npm", "run", "build"]
    depends_on: [lint]
triggers: [push]
```

`.github/workflows/ci.yml`:

```yaml
name: ci
on:
  pull_request:
    types: [opened, synchronize, reopened, ready_for_review]
  workflow_dispatch:
  workflow_call:
permissions:
  contents: read
jobs:
  test:
    if: github.event_name != 'pull_request' || !github.event.pull_request.draft
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: 22
      - run: npm ci
      - run: npm test
      - run: npm run build
```

`.github/workflows/release.yml`:

```yaml
name: release
on:
  push:
    tags: ["v*"]
permissions: {}
jobs:
  checks:
    uses: ./.github/workflows/ci.yml
    permissions:
      contents: read
  publish:
    needs: checks
    runs-on: ubuntu-latest
    steps:
      - run: echo "your publishing steps"
```

Give `publish` no `if: always()`: then a check that fails or is skipped stops the release.

## Start in your repo

preci can write the first `.preci.yml` from what your repo already has:

<!-- run -->
```sh
preci init --yes
```

Then turn on the check before each push:

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

If you want to keep your workflows as they are, you don't have to rewrite them:
[Pay less for hosted CI](ci-cost.md#stop-paying-twice) shows how a job skips what already passed on
your computer.

## Next

- [Choose your checks](checks.md)
- [Use it with GitHub Actions](github-actions.md)
