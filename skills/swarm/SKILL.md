---
name: swarm
description: Split a repetitive coding job across a mix of coding agents using Tiermatic, with checks and a budget.
argument-hint: "[workers] [--mix name:count,...] [--budget dollars] <job>"
disable-model-invocation: true
---

Run this job with Tiermatic: $ARGUMENTS

1. Read `tiermatic.yml` if there is one, and reuse its workers. Otherwise run `tiermatic init` for the format, then
   replace the example. `--mix kimi:4,glm:2` sets worker counts. A bare number is the total number of workers.
   If a named worker isn't defined and you don't know its exact model name, ask. Don't guess.
2. Decide whether the job suits a swarm. It needs separate pieces that don't change the same files, and a command
   that can tell good work from bad. If it doesn't, say so and stop.
3. If `tiermatic recipes` lists one that fits, start from `tiermatic init <recipe>`. Otherwise write `for_each` (or `list`), `prompt`, `only_changes` and the check commands. A check must fail when the work is
   missing or empty. Try each one on the current code to confirm that it does.
   If the work has stages that build on each other, start from `tiermatic init jobs` and give each job its own budget.
   Set `try_checks: true`, so Claude workers can run the checks before they hand work in.
4. Put cheap workers in the first tier and one strong worker in the last. Set `budget.total` from `--budget`. If it
   wasn't given, ask.
5. Run `tiermatic plan`. Show the person the tasks, workers, checks and budget, and wait for them to agree.
   `up` spends real money.
6. Run `tiermatic up` in the background. When it ends, read `tiermatic report`, `tiermatic notes`, and `tiermatic logs <task>` for
   failures. `tiermatic up --resume --retry-failed` tries failures again and costs more, so ask before running it.
7. Run `tiermatic merge`, then review the branch yourself. Passing the checks isn't proof that the work is good.
   Report what was accepted, what wasn't and why, and the cost for each worker. Leave merging into their own branch
   to them. If they ask for a pull request, show them `tiermatic pr --dry-run` first.

If they want it on a timer, do steps 1 to 5 first, then give them the `tiermatic wake --at HH:MM` command to run
themselves. Tell them the budget applies to every wake-up that finds work, that it waits until
they merge or delete the last branch, and that the computer has to be awake.
