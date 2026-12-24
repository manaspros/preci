# Test prompts and agents

A changed prompt can make answers worse without breaking a test. An eval measures the score before and after your
change, within a budget that you set, and fails the push when it got clearly worse.

This is for repos that already have evals. **It calls the model with your own API key, and that costs money.**

## Add one

```yaml
checks:
  answers:
    kind: eval
    run: [npx, promptfoo, eval, -c, promptfooconfig.yaml]
    paths: ["prompts/**"]
    eval:
      tool: promptfoo
      budget: { tokens: 200000 }
```

- `paths` keeps it from running for changes that have nothing to do with the prompts.
- `budget` is required. It is for everything together: all trials, before and after your change.

Then try it:

```sh
preci run --only answers
```

## Which tools work

| `tool` | `run` calls |
|---|---|
| `promptfoo` | `promptfoo eval` |
| `deepeval` | your DeepEval command |
| `inspect` | `inspect eval` |
| `claude-plugin` | `claude plugin eval` |
| `cases` | any program of yours that writes the file below |

Your own program writes its scores to the path in `PRECI_EVAL_OUT`:

```json
[{ "id": "greets", "input": "hello", "score": 1 }]
```

A score is between 0 and 1. If a script of yours calls promptfoo, inspect or `claude plugin eval`, tell preci with
`output` where the results land.

## What happens

1. Evals run last, one at a time, and only if nothing else failed.
2. preci measures your change and the base branch, three times each. The result of the base is kept for seven days.
3. It compares each case with itself and works out whether the difference is more than chance.

| Result | Meaning | The check |
|---|---|---|
| `passed` | not worse, as far as the numbers can tell | passes |
| `regressed` | clearly worse, by more than `max_drop` | fails |
| `below_minimum` | the score is under `min_score` | fails |
| `inconclusive` | too much noise, or fewer than 5 cases | passes with a warning, or fails with `on_inconclusive: fail` |
| `partial` | the budget or the time ran out, or the tool crashed twice | fails |
| `no_base` | the base branch doesn't have this check yet | passes |

## Set the bar

```yaml
    eval:
      tool: promptfoo
      budget: { usd: "2.00" }
      prices:
        your-model-name: { input: "3.00", output: "15.00" }
      trials: 5
      min_score: 80
      max_drop: 3
      on_inconclusive: fail
```

- `min_score` and `max_drop` are points out of 100. Without them, a drop of up to 5 points is accepted and there is
  no lowest score.
- For a budget in dollars, give the `prices` per million tokens. preci has no price list of its own. The numbers above
  are examples.
- More `trials` cost more and say more. 3 is the default, 20 the most.

## How the budget holds

preci puts a meter on your computer between the tool and the model. It estimates each call before it goes out and
refuses the one that would go over the budget. It sees calls to Anthropic and OpenAI, or to the address in
`ANTHROPIC_BASE_URL` and `OPENAI_BASE_URL`.

**A tool that ignores these addresses isn't metered.** If it reports its tokens, preci notices and the result is
`partial`. If it doesn't, the report says that no model calls were seen.

## Next

- Every key: [`eval` in the policy reference](../reference/policy-files.md#eval)
- One budget for a whole org: [Run your own server](../getting-started/org-self-host.md)
