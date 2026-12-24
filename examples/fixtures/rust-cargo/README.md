# rust-cargo fixture

A tiny Cargo library with two tests (`adds`, `clamps`) run by `cargo test`.
It has no dependencies, so it builds offline. It is not a workspace member of preci itself.

- **base**: both tests pass.
- **break**: `add` subtracts, so exactly 1 test fails: `tests::adds` in `src/lib.rs`.
- **fix**: restores `add`; everything passes.
