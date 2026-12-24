# node-vitest fixture

A real vitest + eslint + typescript project with a committed `package-lock.json`.
`FixtureRepo::npm_install()` runs `npm ci` once per lockfile hash and links `node_modules` in.
Scripts: `npm test` (`vitest run`), `npm run lint` (`eslint .`), `npm run typecheck` (`tsc --noEmit`).
It deliberately has no `ci` script, so discovery sees the three checks separately.

## base

The only failure is `billing › rounds cents` (`src/billing/cents.test.ts`, `expected 1 to be 1.01`):
the base branch is already red. Lint and typecheck pass.

## break (overlay on base)

Reproduces the digest example in the design spec, section 6.5:

| What | Where |
| --- | --- |
| 1 new failing test, `auth › rejects expired token`: `expected 401, received 200` | `src/auth/login.test.ts:58` (cause: `login()` gained a clock-skew grace period) |
| 1 `.skip` added, on `auth › refreshes session` | `src/auth/login.test.ts:44` |
| 1 deleted test (`slugifies`; the whole file is removed with `slug.test.ts.preci-delete`) | `src/util/slug.test.ts` |
| 3 eslint `no-unused-vars` errors | `src/api/user.ts:12,19,33` |

`billing › rounds cents` still fails, so it stays BASE-FAILING. Typecheck still passes.
Line numbers are asserted by tests; do not reflow `login.test.ts`.

## fix (overlay on base + break)

Restores `login.ts`, un-skips the test, restores the deleted test file and removes the unused
variables. Everything passes except the base failure `billing › rounds cents`.
