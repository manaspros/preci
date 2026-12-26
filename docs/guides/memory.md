<!-- fixture: python-pytest -->

# Memory

Several agents can work on one computer without their checks using up its memory. When memory does run
out, preci never calls that a pass, and tells you that your code is not the problem.

You don't have to turn anything on. It covers the checks that **preci** starts. It does not cover a
command that an agent starts by itself, such as a plain `npm test`. Start that with
[`preci -- npm test`](../concepts.md#your-own-commands).

`preci add memory` does that by itself for plain build and test commands in Claude Code. Commands with pipes,
`&&` or redirections are left alone.

## See what is going on

<!-- run -->
```sh
preci status
```

`preci status` shows the checks that run now and the ones that wait. This prints the rules, and the
settings that preci gives to each tool:

<!-- run contains="memory" -->
```sh
preci explain memory
```

## Give a check a limit

```yaml
checks:
  e2e:
    run: [npm, run, e2e]
    memory: 4GB
```

When `e2e` and everything it starts use more than 4 GB together, preci stops this check and nothing
else.

## How a check gets its turn

- Before each check, preci looks at the free memory and the cores. It counts the most that this check
  used here in the last 14 days. The first time it guesses from the kind of tool. It keeps some memory
  free for your other programs. One check can always run.
- All preci runs of your user share one budget, in every repo and worktree. A check that has to wait
  says its place in the line and what it waits for.
- The line is first come, first served. A check that fits may pass one that doesn't fit yet, at most
  three times. After 10 minutes behind other runs, a check gives up.
- Two runs of the same commit share one result.
- When several checks run at once, each tool gets fewer workers. preci sets only variables that the
  tool documents, and never one that you or the repo has set. Your own number of cargo jobs wins, whether
  it is in the command (`-j`), in `CARGO_BUILD_JOBS` or in a cargo config.
  A preci that runs inside a check knows from `PRECI_SET` which variables the outer preci set. It may
  lower those, and never raises them.
- Checks run with a lower priority than your other programs, so beside other heavy work they take
  longer. On Windows a low priority can mean no processor time at all, above all on battery. A check
  that gets next to none for 10 seconds goes on with normal priority. A preci inside such a check
  still starts its own checks below normal, and there a program can't choose another priority.

## When memory runs out

preci runs the check once more, alone, with a quarter of the workers that it had, and never fewer than
one. If that passes, it remembers that number for 14 days. The pass counts as a normal one only when
preci itself measured the shortage the first time: free memory was low, preci stopped the check, or the check reached its own `memory` limit.

Words such as `MemoryError`, or an exit code such as 137, prove nothing. Then the first failure counts,
with a hint about memory. If the first try also found another problem, there is no second try.

If memory runs out in the second try too, the check has no result. The report says `NOT CHECKED` and
`not enough memory` or `not enough disk space`. Such a run is never a pass, and is never signed off.

## Does the push go ahead?

| What happened | The push |
|---|---|
| The computer ran out of memory or disk space, and nothing else is wrong | goes ahead, not checked, so that hosted CI checks it |
| Another check failed | is stopped |
| The output has another error that the shortage doesn't explain | is stopped |
| The output speaks of too little memory or disk space, but preci didn't measure it | is stopped |
| The check went over its own `memory` limit, or a tool over a limit of its own | is stopped |
| The check suddenly needs over twice as much as before, and over 1 GB more | is stopped |
| `on_no_resources: block` is set | is stopped |

To hold the push also when the computer is short, set this in `.preci.yml` or in the shared checks:

```yaml
on_no_resources: block
```

A change can't loosen this for itself: the setting on the default branch counts. preci never holds a
`git commit`.

## Next

- The run takes longer than your agent waits: [When an agent is cut off](long-runs.md)
- Make the checks themselves shorter: [Slow checks](slow-tests.md)
