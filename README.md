# Tiermatic

Give work to a mix of coding agents and keep only what passes your checks.

Think of it as something like Docker Compose for coding agents. One YAML file describes the workers, the tasks, the
checks and the budget. `tiermatic up` runs it, and `ps`, `logs` and `down` do what you'd expect. It doesn't use Docker or
containers.

Describe a job, such as "write tests for every service". Tiermatic splits it into tasks and hands them to low-cost
models first. It checks each result in a clean checkout, and passes failures up to better models. At the end it
shows what each model cost **per accepted task**.

It drives the agents you already have: Claude Code, Codex, OpenCode (for Kimi, GLM, MiniMax and others), or any
command that reads a prompt.

> **Early version.** It runs on one macOS or Linux machine. See [What it doesn't do yet](#what-it-doesnt-do-yet).

## Start

You need Git, Rust 1.89 or later, and at least one agent installed and signed in. Claude Code has to be 2.1.248 or later,
because Tiermatic uses its `--restricted` option.

```bash
cargo install --path .
```

Then, in the repository you want work done on:

```bash
tiermatic init unit-tests     # create tiermatic.yml from a recipe, then edit it
tiermatic plan                # show the tasks, workers and budget without running anything
tiermatic up                  # run it
tiermatic notes               # read likely bugs and other things the workers noticed
tiermatic merge               # combine accepted work on a new branch
tiermatic pr                  # or push it and open a draft pull request
```

While it runs: `tiermatic ps`, `tiermatic logs <task>` and `tiermatic down`. Afterwards: `tiermatic report`.
`tiermatic wake --at 02:00` does this on a timer: see [Waking up for work](#waking-up-for-work).
If a run stops, `tiermatic up --resume` carries on: see [Stopping and carrying on](#stopping-and-carrying-on).

## Recipes

A recipe is a ready-made set of tasks and checks. You add the workers and the budget.

```yaml
use: unit-tests
with:
  files: src/**/*.js
  run: node --test {test}
```

| Recipe | What it does | How it checks |
|---|---|---|
| `unit-tests` | Writes tests for each file that has none | Puts bugs in the code, one at a time. The tests must catch at least 70% of the small ones and 70% of the tougher ones. |
| `lint-fixes` | Fixes lint errors file by file | The linter and your tests must pass, and no `eslint-disable`, `@ts-ignore`, `noqa` or similar can be added. |

Files that need no work are skipped at no cost. `tiermatic recipes` lists every setting. Any `setup`, `accept` or
`final` entries of your own are added to the recipe's.

Two limits. `unit-tests` makes text changes. Small ones swap `<` for `>=` or `1` for `2`. Tougher ones remove a filter,
skip a step, force a condition true or false, or leave out one part of a check. A file with little logic gets few bugs,
some bugs make no real difference, and in compiled languages a change that doesn't compile counts as caught. `lint-fixes` can only notice changed
behaviour that your tests cover.

To write your own, copy one from [recipes/](recipes) and use its path: `use: ./my-recipe.yml`. A recipe can't choose
workers or set a budget, but its commands run on your machine, so read other people's before using them.

## The file

Without a recipe, you describe the tasks and checks yourself:

```yaml
goal: Give every service a useful set of unit tests

workers:
  kimi: { agent: opencode, model: openrouter/<kimi model>, count: 4 }
  glm:  { agent: opencode, model: openrouter/<glm model>, count: 2 }
  opus: { agent: claude, model: opus }

tasks:
  for_each: services/*
  prompt: Write unit tests for {item}.

setup: [npm ci]

accept:
  - only_changes: "{item}/**/*.test.ts"
  - run: npm test -- {item}

escalate: [[kimi, glm], opus]    # kimi and glm share the work; opus gets what they can't do

budget: { total: 5.00, per_task: 0.50 }
```

[examples/tiermatic.yml](examples/tiermatic.yml) explains the settings. Worth knowing:

- **Checks decide everything.** `npm test` alone passes when a worker adds an empty test. Use checks that fail when
  the work is missing.
- **There are four kinds of check:** `run`, `only_changes`, `no_new` (text a change can't add) and `catches_bugs`
  (tests must fail when the code is broken).
- **`{item}` has parts.** For `src/money.js`, `{dir}` is `src`, `{stem}` is `money` and `{ext}` is `js`.
- **`skip_if` saves money.** It's a command that passes when a task needs no work.
- **`tries: 2` is often worth it.** A cheap model usually costs less to ask again than a strong one costs to ask once.
- **`share: true` lets workers learn from each other.** Each new attempt sees recent tips from the other tasks, and why
  their work was turned down. It's off by default: in our small trial (four runs of the same seven tasks) it made no
  difference to how many passed or what they cost.
- **`try_checks: true` lets Claude workers run your check commands before they hand work in.** Without it they can't run
  the tests they write, so more work is turned down. They get one tool that runs those commands and nothing else, so they
  still have no shell. The files `tiermatic init` makes turn it on. If you write your own, add it, because it's off unless
  you do. It runs in the worker's copy, so a command that writes files outside `only_changes` can get the work turned
  down, unless Git ignores them.
- **Check types too.** Passing tests can still contain type errors, because most test runners don't look for them. In a
  TypeScript project, add a `run` check that type-checks the changed file.
- **`only_changes` stops cheating.** Without it, a worker can pass by editing the checks.
- **Workers start from your last commit.** They don't see uncommitted changes.
- **Checks see few environment variables.** Name any others they need in `pass_env`.

## Several jobs in order

One file can hold a list of jobs. Tasks inside a job run side by side, and the jobs run one after another. Each job starts
from the accepted work of the ones before it, and works out its tasks at that point.

```yaml
workers:
  haiku: { agent: claude, model: haiku, count: 3 }
  opus: { agent: claude, model: opus }
escalate: [haiku, opus]
budget: { total: 10.00, per_task: 0.50 }

jobs:
  - name: lint
    budget: { total: 3.00 }
    use: lint-fixes
    with: { files: "src/**/*.js", lint: "npx eslint {item}", test: npm test }
    final: [npx eslint src]
  - name: tests
    use: unit-tests
    with: { files: "src/**/*.js", run: "node --test {test}" }
```

`tiermatic init jobs` creates a fuller version.

- **Workers, `setup`, limits and the rest are shared.** A job can replace any of them with its own.
- **A failed task doesn't stop the run.** Add `required: true` to a job that later ones depend on.
- **`budget` beside `jobs` covers the whole run.** A job's own `budget` is the most it can use. When it gets there, its
  other tasks are left for later and the next job starts. Without these, the first job could use all the money, and
  `tiermatic plan` says so.
- **A job's `final` checks also apply to every later job.** If one fails, the run stops and names the job the check came
  from. `tiermatic merge` then uses the last good commit, and the failed work is kept on `tiermatic/<run>-failed`.
- **Later jobs in `tiermatic plan` are estimates,** because earlier jobs can change the files.
- **You get one branch and one pull request,** grouped by job.

## How work is accepted

1. Before paying for a task, Tiermatic runs its checks on the unchanged code. If they already pass, the task is skipped.
   If a check doesn't mention `{item}`, it can't show whether that task is done, so you get a warning and the work goes
   ahead.
2. A worker makes the change in its own copy, starting from the work accepted so far.
3. The change is checked in a clean checkout.
4. If other work was accepted meanwhile, the change goes on top of it and its `run` checks run again. Planted bugs are
   only repeated if the change or the code it tests is different.
5. If it conflicts or fails there, that counts as a failed try. The next one starts from the latest work and is told why.

## Stopping and carrying on

Progress is saved at each step, so after a crash, `tiermatic down` or running out of money, this carries on without paying
again for finished work:

```bash
tiermatic up --resume              # add --budget 10 to raise the limit
```

It leaves failed tasks alone. To try those again:

```bash
tiermatic up --resume --retry-failed
```

They start with the best workers, who see why the last attempt was turned down. Each gets a fresh `per_task` allowance. It
says the most this could cost before it starts, but it doesn't stop to ask. Both commands use the settings the run began with, so
after editing `tiermatic.yml`, start a new run.

## Waking up for work

`tiermatic wake` checks whether there's anything to do. If there is, it does it. If not, it goes back to sleep.

```bash
tiermatic wake --at 02:00          # every day at 02:00. Use commas for several times.
tiermatic wake --every 2h          # now, and then every two hours
tiermatic wake                     # check once and exit, for cron
```

- **Checking is free.** No model is involved. It reads the file again each time and looks at your last commit.
- **It puts accepted work on a branch, then waits.** It does nothing more, and spends nothing, until you merge that branch
  or delete it. It recognises merge commits, squashes and rebases, once they're in your last commit. Pull requests are
  still up to you: `tiermatic pr`.
- **It doesn't pay for the same work twice.** It knows a task by what the file holds, the prompt and the checks. Change any
  of those and it's new work. Rename a job or change the budget and it isn't. That covers tasks that failed too: to
  try those again, use `tiermatic up --resume --retry-failed`.
- **The budget is for each wake-up that finds work,** so `total: 5.00` can mean $5 each time. A budget is required.
- **It picks up what was left.** That means tasks a job's own budget didn't reach, and runs cut short by a crash.
- `tiermatic ps` shows when it wakes next. `tiermatic down` stops it. It doesn't fetch, so pull first if the work
  arrives from elsewhere.

It has to be left running. To close the terminal and keep it going:

```bash
nohup tiermatic wake --at 02:00 > tiermatic.log 2>&1 &
```

**It can't wake a computer that's asleep.** If the time passes while it's asleep, the check happens when it next wakes.
A Mac can be set to wake itself just before, with `sudo pmset repeat wake MTWRFSU 01:59:00`. That replaces any repeating
schedule you already have. While it's working, Tiermatic stops the Mac from dozing off, but closing the lid still puts
it to sleep.

## Formatting

`format` tidies the files each worker changed, before the checks run:

```yaml
format: npx prettier --write {changed}
```

`{changed}` stands for those files, and nothing else in the repository is changed. Use a list for several commands.

## Pull requests

`tiermatic pr` combines the accepted work, pushes the branch and opens a **draft** pull request. The description lists
what changed, which model wrote it, the checks it passed and anything left out. It needs GitHub's `gh`, signed in.

- `--dry-run` shows the title and description without pushing.
- `--ready` skips the draft stage. `--base` and `--title` replace the defaults.
- `title` and `commit` in the file set the wording, as in `commit: Add tests for {item}`.
- It stops if the run started from commits that aren't on the base branch yet, so it can't publish unfinished work.
- It never force-pushes, and it doesn't include costs.

## Costs

Claude Code and OpenCode report what they spend. On a subscription, Claude's figure is what the API would have
charged. Codex reports only tokens, so give it a `price` per million tokens or a flat `cost_per_attempt`.

Each attempt sets aside its task's remaining budget before it starts, and gives back what it doesn't use. If an agent
doesn't say what it spent, for example because it timed out, it is charged the whole amount. **The budget
stops new work, not work already running.** Claude Code is told its allowance but checks it only between steps, so it
can go a little over. Other agents aren't told, so they can go further over. Leave some room.

## Safety

Workers run code written by models on your machine.

- Each works in its own copy of the repository, which can't move your branches. Nothing touches your checkout, and
  `merge` only ever creates a new branch. Only `pr` sends anything to GitHub.
- Claude workers can't run commands unless you set `shell: true`. With `try_checks: true` they can run your check commands,
  which run the code they've just written. Codex uses its workspace sandbox. OpenCode follows
  its own permission settings.
- **Checks aren't sandboxed.** They run with your user account, and testing a worker's code means running it. Use a
  container or a spare machine for repositories or models you don't trust.
- **Agents see your environment variables.** They start with the same ones you have, unlike checks. Run Tiermatic from a
  terminal that doesn't hold secrets they shouldn't see.
- Your code is sent to whichever model providers you choose.

[SECURITY.md](SECURITY.md) says more, and how to report a problem.

## When it helps

It suits jobs made of many separate pieces with a clear test for "done": tests, migrations, lint fixes, type
annotations, translations. It doesn't suit several agents changing the same feature. Try a few tasks with one strong
model first. If the mix isn't cheaper per accepted task, you don't need this.

## What it doesn't do yet

- Wake a computer that's asleep, or start itself after a restart
- Run workers on other machines, over SSH or on cloud VMs
- Run checks in containers
- Split a goal into tasks with a model. You list the tasks or give a pattern. The [`/swarm` skill](skills/swarm/SKILL.md)
  for Claude Code can write the file for you.

To install the skill, copy it to your Claude Code skills folder:

```bash
cp -R skills/swarm ~/.claude/skills/
```

## Development

```bash
cargo test
```

The tests use shell scripts in place of agents, so they cost nothing. They take about a minute.

Before sending a change, also run:

```bash
cargo fmt --check
```

```bash
cargo clippy --all-targets
```

## Licence

Copyright 2026 Segment8 LTD. Licensed under [Apache 2.0](LICENSE).
