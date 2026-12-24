# go-mod fixture

A tiny Go module with two tests (`TestAdd`, `TestDiv`) run by `go test ./...`.

- **base**: both tests pass.
- **break**: `Add` subtracts, so exactly 1 test fails: `TestAdd` in `calc/calc_test.go`
  (`Add(2, 3) = -1, want 5`).
- **fix**: restores `Add`; everything passes.
