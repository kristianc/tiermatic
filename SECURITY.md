# Security

Tiermatic runs code written by AI models on your computer, under your user account. Use it on repositories, recipes and models you trust, or run it in a container or on a spare machine.

## What it does to limit the risk

- Each worker gets its own copy of the repository. Tiermatic never changes your checkout or your existing branches. `merge` creates a new branch, and only `pr` sends anything to GitHub. It never force-pushes.
- Claude workers run in Claude Code's restricted mode, with no shell, unless you set `shell: true`. With `try_checks: true` they can start your check commands and nothing else. The files `tiermatic init` makes turn this on.
- Codex workers run in Codex's own workspace sandbox.
- Links and submodules in a worker's change are refused. With `only_changes`, so is any file outside the task.
- File names reach shell commands as variables, so a file's name can't run anything.
- Checks start with a small set of environment variables, plus those named in `pass_env`.
- A recipe can't choose workers or set a budget.

## What it does not protect against

- **Checks aren't sandboxed.** Testing a worker's code means running it, with your access to files and the network.
- **Agents with a shell can reach outside their copy.** OpenCode follows its own permission settings. A `command` worker, or a Claude worker with `shell: true`, can do whatever you can.
- **Agents see your environment variables,** including any keys in them.
- **A recipe or `tiermatic.yml` can run any command.** Read other people's before using them.
- Text in your repository can try to steer a model. Checks limit what is accepted, but they are not a security review. Review the branch before you merge it.
- `args` on a worker is passed straight to the agent, so it can turn off that agent's own protections.
- Logs and prompts are kept in `.tiermatic` in your repository, and may hold parts of your code.
- A budget stops new work, not work already running.

## Reporting a problem

Please report security problems privately, by email to security@segment8.com, not in a public issue.

Say what you found, how to repeat it, and which version or commit you used.
