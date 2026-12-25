# gh-workflow fixture

`.github/workflows/ci.yml` has one job, `build`, with four steps:

1. `uses: actions/setup-node@v4` (a known action preci can skip or emulate)
2. `run:` `git --version && echo "lint ok"` (step name `lint`)
3. `run:` `git --version && echo "test ok"` (step name `test`)
4. `uses: some/unknown@v1` (an action preci cannot run; it must report it as unsupported)

- **base**: both `run:` steps pass.
- **break**: the `test` step becomes `exit 1`, so exactly 1 `run:` step fails.
- There is no `fix/` overlay: restore the base workflow instead.
