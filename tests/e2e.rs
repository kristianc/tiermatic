//! Runs the real program against real Git repositories, with shell scripts standing in for agents.

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct Project {
    dir: TempDir,
    cache: TempDir,
}

impl Project {
    fn new(files: &[&str], config: &str) -> Self {
        let project = Self { dir: tempfile::tempdir().unwrap(), cache: tempfile::tempdir().unwrap() };
        for file in files {
            let path = project.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "start\n").unwrap();
        }
        project.git(&["init", "-q", "-b", "main"]);
        project.git(&["config", "user.name", "Test"]);
        project.git(&["config", "user.email", "test@example.com"]);
        project.git(&["add", "-A"]);
        project.git(&["commit", "-qm", "start"]);
        project.configure(config);
        project
    }

    fn configure(&self, config: &str) {
        std::fs::write(self.path().join("tiermatic.yml"), config).unwrap();
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git").current_dir(self.path()).args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tiermatic"));
        command.current_dir(self.path()).env("XDG_CACHE_HOME", self.cache.path()).args(args);
        command
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let Output { status, stdout, stderr } = self.command(args).output().unwrap();
        let text = String::from_utf8_lossy(&stdout).into_owned() + &String::from_utf8_lossy(&stderr);
        (status.code().unwrap_or(-1), text)
    }

    fn leftovers(&self) -> usize {
        let tiermatic = self.cache.path().join("tiermatic");
        let Ok(repos) = std::fs::read_dir(tiermatic) else { return 0 };
        repos.flat_map(|repo| std::fs::read_dir(repo.unwrap().path()).unwrap()).count()
    }
}

/// Two tiers of scripted workers. `good` is what an accepted file must contain.
fn ladder(cheap: &str, senior: &str) -> String {
    format!(
        r#"
workers:
  cheap: {{ agent: command, command: [sh, -c, {cheap:?}], cost_per_attempt: 0.10, count: 2 }}
  senior: {{ agent: command, command: [sh, -c, {senior:?}], cost_per_attempt: 0.50 }}
tasks: {{ for_each: "src/*", prompt: "Fix {{item}}" }}
accept:
  - only_changes: "{{item}}"
  - run: grep -q good {{item}}
escalate: [cheap, senior]
budget: {{ total: 10, per_task: 1 }}
"#
    )
}

const GOOD: &str = r#"echo good > "$TIERMATIC_ITEM""#;

#[test]
fn failures_move_up_with_the_reason_and_accepted_work_merges() {
    let cheap = r#"case $TIERMATIC_ITEM in *b) echo bad;; *) echo good;; esac > "$TIERMATIC_ITEM""#;
    let senior = r#"grep -q 'earlier attempt was turned down' && echo good > "$TIERMATIC_ITEM""#;
    let project = Project::new(&["src/a", "src/b", "src/c"], &ladder(cheap, senior));
    let head = project.git(&["rev-parse", "HEAD"]);

    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("3 of 3 tasks accepted. Cost: $0.800"), "{text}");
    assert!(text.contains("`grep -q good src/b` failed"), "{text}");
    assert_eq!(project.leftovers(), 0);

    let (code, text) = project.run(&["merge"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(project.git(&["show", "tiermatic/1:src/b"]), "good");
    assert_eq!(project.git(&["rev-list", "--count", "main..tiermatic/1"]), "3");

    assert_eq!(project.git(&["rev-parse", "HEAD"]), head, "the user's branch moved");
    assert_eq!(project.git(&["status", "--porcelain"]), "?? tiermatic.yml", "the user's checkout changed");
    assert!(project.run(&["merge"]).1.contains("already exists"));
}

#[test]
fn a_worker_cannot_pass_by_changing_something_else() {
    let cheat = r#"echo good > "$TIERMATIC_ITEM"; echo cheat > checks"#;
    let project = Project::new(&["src/a", "checks"], &ladder(cheat, cheat));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("Changed files outside the task: checks"), "{text}");
    assert!(project.run(&["merge"]).1.contains("no accepted work"));
}

#[test]
fn a_link_out_of_the_checkout_is_refused() {
    let link = r#"rm "$TIERMATIC_ITEM"; ln -s /etc/hosts "$TIERMATIC_ITEM""#;
    let project = Project::new(&["src/a"], &ladder(link, link));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("Links and submodules"), "{text}");
}

#[test]
fn tampering_with_git_in_the_workspace_reaches_nothing() {
    let tamper = r#"
        printf '#!/bin/sh\ntouch "%s/pwned"\n' "$HOME" > .git/hook; chmod +x .git/hook
        git config core.fsmonitor "$PWD/.git/hook"
        git -c core.fsmonitor=false branch -f main HEAD
        git -c core.fsmonitor=false -c user.name=x -c user.email=x@x commit -q --allow-empty -m sneaky
        echo good > "$TIERMATIC_ITEM""#;
    let project = Project::new(&["src/a"], &ladder(tamper, tamper));
    let home = tempfile::tempdir().unwrap();
    let before = project.git(&["for-each-ref"]);
    let head = project.git(&["rev-parse", "HEAD"]);
    let output = project.command(&["up"]).env("HOME", home.path()).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    assert!(!home.path().join("pwned").exists(), "the workspace's git settings were trusted");
    assert_eq!(project.git(&["for-each-ref", "refs/heads", "refs/tags"]), before);
    assert_eq!(
        project.git(&["log", "--format=%s", &format!("{head}..refs/tiermatic-runs/1")]),
        "src/a",
        "a commit slipped in"
    );
}

#[test]
fn file_names_are_never_run_as_shell() {
    let name = "src/$(touch pwned)`touch pwned`;touch pwned";
    let project = Project::new(&[name], &ladder(GOOD, GOOD));
    let (code, text) = project.run(&["up", "--keep"]);
    assert_eq!(code, 0, "{text}");
    let found = Command::new("find").arg(project.cache.path()).args(["-name", "pwned"]).output().unwrap();
    assert!(found.stdout.is_empty(), "{}", String::from_utf8_lossy(&found.stdout));
}

#[test]
fn the_budget_holds_and_a_run_can_carry_on_with_more() {
    let files = ["src/a", "src/b", "src/c", "src/d", "src/e"];
    let config = ladder(GOOD, GOOD).replace("total: 10, per_task: 1", "total: 0.30, per_task: 0.10");
    let project = Project::new(&files, &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("3 of 5 tasks accepted. Cost: $0.300"), "{text}");
    assert!(text.contains("the budget is used up"), "{text}");

    let (code, text) = project.run(&["up", "--resume", "--budget", "0.50"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("5 of 5 tasks accepted. Cost: $0.500"), "{text}");
}

#[test]
fn a_broken_agent_stops_the_run_instead_of_escalating_everything() {
    let project = Project::new(&["src/a", "src/b"], &ladder("echo not logged in >&2; exit 1", GOOD));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("no working agents") && text.contains("not logged in"), "{text}");
    assert!(!text.contains("senior"), "work went to the expensive worker: {text}");
}

#[test]
fn conflicting_work_is_done_again_on_top_of_what_got_there_first() {
    // Both start from the same commit, because each waits for the other to have started.
    let script = r#"touch "$XDG_CACHE_HOME/$TIERMATIC_ITEM"; cp /dev/stdin "$XDG_CACHE_HOME/prompt-$TIERMATIC_ITEM"
        until [ -e "$XDG_CACHE_HOME/x" ] && [ -e "$XDG_CACHE_HOME/y" ]; do sleep 0.05; done
        [ "$(cat shared)" = start ] || cp shared "$XDG_CACHE_HOME/seen"; echo "good $TIERMATIC_ITEM" > shared"#;
    let config = ladder(script, script)
        .replace(r#"for_each: "src/*", prompt: "Fix {item}""#, "list: [{ item: x, prompt: p }, { item: y, prompt: p }]")
        .replace("only_changes: \"{item}\"", "only_changes: shared")
        .replace("good {item}", "good shared");
    let project = Project::new(&["shared"], &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("conflicts with work accepted since"), "{text}");
    assert!(text.contains("2 of 2 tasks accepted. Cost: $0.700"), "the conflict should cost one more try: {text}");
    let seen = std::fs::read_to_string(project.cache.path().join("seen")).unwrap();
    assert!(seen.starts_with("good "), "the second try started from old code: {seen}");
    assert_eq!(project.run(&["merge"]).0, 0);
    assert_eq!(project.git(&["show", "tiermatic/1~1:shared"]), seen.trim());
}

#[test]
fn a_failing_final_check_creates_no_branch() {
    let project = Project::new(&["src/a"], &format!("{}final: ['false']\n", ladder(GOOD, GOOD)));
    assert_eq!(project.run(&["up"]).0, 0);
    let (code, text) = project.run(&["merge"]);
    assert_eq!(code, 1, "{text}");
    assert_eq!(project.git(&["branch", "--list", "tiermatic/*"]), "");
}

#[test]
fn down_stops_a_run_which_can_then_resume() {
    let slow = r#"[ -e "$XDG_CACHE_HOME/go" ] || sleep 60; echo good > "$TIERMATIC_ITEM""#;
    let project = Project::new(&["src/a", "src/b", "src/c"], &ladder(slow, GOOD));
    let mut up = project.command(&["up"]).spawn().unwrap();
    let started = Instant::now();
    while !project.run(&["ps"]).1.contains("2 running") {
        assert!(started.elapsed() < Duration::from_secs(20), "the run never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(project.run(&["ps"]).1.contains("$0.00 charged, $2.00 set aside"));
    assert!(project.run(&["up"]).1.contains("already running"));
    let (code, text) = project.run(&["down"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(up.wait().unwrap().code(), Some(2));
    assert_eq!(project.leftovers(), 0);

    std::fs::write(project.cache.path().join("go"), "").unwrap();
    let (code, text) = project.run(&["up", "--resume"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("3 of 3 tasks accepted"), "{text}");
}

#[test]
fn a_crash_keeps_the_money_on_the_books() {
    let project = Project::new(&["src/a"], &ladder("sleep 60", GOOD));
    let mut up = project.command(&["up"]).spawn().unwrap();
    let started = Instant::now();
    while !project.run(&["ps"]).1.contains("1 running") {
        assert!(started.elapsed() < Duration::from_secs(20), "the run never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    up.kill().unwrap();
    up.wait().unwrap();
    let (_, text) = project.run(&["ps"]);
    assert!(text.contains("stopped unexpectedly") && text.contains("$1.00 set aside"), "{text}");
}

#[test]
fn spending_needs_a_limit_or_an_explicit_choice() {
    let config = ladder(GOOD, GOOD).replace("budget: { total: 10, per_task: 1 }", "");
    let project = Project::new(&["src/a"], &config);
    assert!(project.run(&["up"]).1.contains("--no-budget"));
    assert_eq!(project.run(&["up", "--no-budget"]).0, 0);
}

#[test]
fn the_example_is_valid() {
    let project = Project::new(&["services/a/index.ts"], "");
    std::fs::remove_file(project.path().join("tiermatic.yml")).unwrap();
    assert_eq!(project.run(&["init"]).0, 0);
    let (code, text) = project.run(&["plan"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("Tasks: 1"), "{text}");
    assert_eq!(project.run(&["init"]).0, 1, "init must not overwrite");

    let project = Project::new(&["src/a.js"], "");
    std::fs::remove_file(project.path().join("tiermatic.yml")).unwrap();
    assert_eq!(project.run(&["init", "jobs"]).0, 0);
    let (code, text) = project.run(&["plan"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("== 1. lint") && text.contains("== 2. tests"), "{text}");
}

/// A recipe with one scripted worker per tier.
fn with_recipe(recipe: &str, workers: &[&str]) -> String {
    let names: Vec<_> = (1..=workers.len()).map(|n| format!("w{n}")).collect();
    let mut text =
        format!("{recipe}\nescalate: [{}]\nbudget: {{ total: 10, per_task: 1 }}\nworkers:\n", names.join(", "));
    for (name, script) in names.iter().zip(workers) {
        text += &format!("  {name}: {{ agent: command, command: [sh, -c, {script:?}], cost_per_attempt: 0.10 }}\n");
    }
    text
}

const UNIT_TESTS: &str = "use: unit-tests\nwith: { files: 'src/*.sh', run: 'sh {test}' }";

fn unit_test_project(workers: &[&str]) -> Project {
    let project = Project::new(&["src/tested.sh", "src/tested.test.sh"], &with_recipe(UNIT_TESTS, workers));
    std::fs::write(project.path().join("src/double.sh"), "echo $(($1 * 2))\n").unwrap();
    project.git(&["add", "src"]);
    project.git(&["commit", "-qm", "double"]);
    project
}

#[test]
fn unit_tests_must_notice_bugs() {
    let hollow = "echo true > src/double.test.sh";
    let weak = r#"echo '[ -n "$(sh src/double.sh 4)" ]' > src/double.test.sh"#;
    let real = r#"echo '[ "$(sh src/double.sh 4)" = 8 ]' > src/double.test.sh"#;
    let project = unit_test_project(&[hollow, weak, real]);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("w1 · $0.100") && text.contains("still pass when src/double.sh is empty"), "{text}");
    assert!(text.contains("caught 0 of 2 small bugs"), "{text}");
    assert!(text.contains("src/tested.sh  nothing to do"), "{text}");
    assert!(text.contains("1 of 1 tasks accepted. Cost: $0.300"), "{text}");

    let (code, text) = project.run(&["merge"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(project.git(&["diff", "--name-only", "main", "tiermatic/1"]), "src/double.test.sh");
}

#[test]
fn lint_errors_must_be_fixed_not_hidden() {
    let recipe = "use: lint-fixes\nwith: { files: 'src/*', lint: '! grep -v noqa {item} | grep -q bad', test: 'grep -q keep {item}' }";
    let hide = r#"printf 'keep\nbad # noqa\n' > "$TIERMATIC_ITEM""#;
    let delete = r#"echo > "$TIERMATIC_ITEM""#;
    let fix = r#"printf 'keep\nfixed\n' > "$TIERMATIC_ITEM""#;
    let config =
        with_recipe(recipe, &[hide, delete, fix]).replace("test: 'grep -q keep {item}'", "test: 'grep -q keep src/a'");
    let project = Project::new(&["src/a", "src/clean"], &config);
    std::fs::write(project.path().join("src/a"), "keep\nbad\n").unwrap();
    project.git(&["commit", "-qam", "lint error"]);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("adds `noqa`"), "{text}");
    assert!(text.contains("`grep -q keep src/a` failed"), "{text}");
    assert!(text.contains("src/clean  nothing to do"), "{text}");
    assert_eq!(project.run(&["merge"]).0, 0);
    assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "keep\nfixed");
}

#[test]
fn a_mistyped_skip_command_stops_before_spending() {
    let recipe = "use: lint-fixes\nwith: { files: 'src/*', lint: 'no-such-linter {item}', test: 'true' }";
    let project = Project::new(&["src/a"], &with_recipe(recipe, &["true"]));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("can't run"), "{text}");
}

#[test]
fn recipe_examples_and_local_recipes_work() {
    let project = Project::new(&["src/a.js", "src/a.ts"], "");
    for recipe in ["unit-tests", "lint-fixes"] {
        std::fs::remove_file(project.path().join("tiermatic.yml")).unwrap();
        assert_eq!(project.run(&["init", recipe]).0, 0);
        let made = std::fs::read_to_string(project.path().join("tiermatic.yml")).unwrap();
        assert!(made.contains("\ntry_checks: true\n"), "{recipe}: workers should be able to try their checks");
        let (code, text) = project.run(&["plan"]);
        assert_eq!(code, 0, "{recipe}: {text}");
        assert!(text.contains("Tasks: 1") && text.contains("Accepted when:"), "{text}");
    }
    assert!(project.run(&["recipes"]).1.contains("lint-fixes"));

    let own = "params: { files: { help: x } }\ntasks: { for_each: '{files}', prompt: go }\naccept: [{ run: 'true' }]";
    std::fs::write(project.path().join("mine.yml"), own).unwrap();
    project.configure(&with_recipe("use: ./mine.yml\nwith: { files: 'src/*' }", &["true"]));
    let (code, text) = project.run(&["plan"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("Tasks: 2"), "{text}");
}

#[test]
fn changes_are_formatted_before_they_are_checked() {
    let format = r#"format: "for f in {changed}; do tr a-z A-Z < \"$f\" > t && cat t > \"$f\"; done""#;
    let config = format!("{}{format}\n", ladder(GOOD, GOOD)).replace("grep -q good", "grep -q GOOD");
    let project = Project::new(&["src/a b", "src/c"], &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    let (code, text) = project.run(&["merge"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(project.git(&["show", "tiermatic/1:src/a b"]), "GOOD");
    assert_eq!(
        project.git(&["diff", "--name-only", "main", "tiermatic/1"]),
        "src/a b\nsrc/c",
        "only the changed files"
    );
}

#[test]
fn notes_from_workers_are_kept_and_empty_ones_hidden() {
    let noting = r#"case $TIERMATIC_ITEM in *a) echo 'Line 3 looks wrong';; *) echo 'None.';; esac; echo good > "$TIERMATIC_ITEM""#;
    let project = Project::new(&["src/a", "src/b"], &ladder(noting, GOOD));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("notes on 1 of the tasks"), "{text}");
    let (_, text) = project.run(&["notes"]);
    assert!(text.contains("== src/a (cheap)\nLine 3 looks wrong") && !text.contains("src/b"), "{text}");
}

#[test]
fn the_plan_says_when_the_budget_leaves_workers_idle() {
    let config = ladder(GOOD, GOOD).replace("total: 10, per_task: 1", "total: 2, per_task: 1");
    let project = Project::new(&["src/a", "src/b", "src/c"], &config);
    assert!(project.run(&["plan"]).1.contains("Only 2 of the 3 workers can run at once"));
}

#[test]
fn workers_share_what_they_learn_only_when_asked() {
    // Keeps its prompt, leaves a tip, and gets the first file wrong on its first try.
    let worker = r#"cat > /dev/null; printf 'All done\nTip: use the blue one\n'; case $TIERMATIC_ITEM in *a) echo bad;; *) echo good;; esac > "$TIERMATIC_ITEM""#;
    let config = ladder(worker, GOOD).replace("count: 2", "count: 1");
    for share in [false, true] {
        let project = Project::new(&["src/a", "src/b"], &format!("share: {share}\n{config}"));
        let (code, text) = project.run(&["up"]);
        assert_eq!(code, 0, "{text}");
        let prompts: Vec<String> = (1..=3)
            .map(|n| std::fs::read_to_string(project.path().join(format!(".tiermatic/runs/1/{n}/prompt.md"))).unwrap())
            .collect();
        assert_eq!(prompts[1..].iter().any(|p| p.contains("Tip from src/a: use the blue one")), share);
        assert_eq!(prompts[1..].iter().any(|p| p.contains("src/a was turned down")), share);
        assert!(!prompts[0].contains("Workers on other files"));
    }
}

#[test]
fn a_missing_formatter_stops_the_run() {
    let config = format!("{}format: no-such-formatter {{changed}}\n", ladder(GOOD, GOOD));
    let project = Project::new(&["src/a"], &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("can't run") && !text.contains("senior"), "{text}");
}

/// A local "GitHub": a bare repository, and a `gh` that writes down what it was asked.
fn with_github(project: &Project) -> (TempDir, impl Fn(&[&str]) -> (i32, String) + '_) {
    let hub = tempfile::tempdir().unwrap();
    let remote = hub.path().join("remote.git");
    project.git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
    project.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    project.git(&["push", "-q", "origin", "main"]);
    let gh = r#"#!/bin/sh
case "$1 $2" in
  "repo view") echo main;;
  "pr create") printf '%s\n' "$@" > "$HUB/args"; cat > "$HUB/body"; echo https://github.example/pull/1;;
esac"#;
    let bin = hub.path().join("gh");
    std::fs::write(&bin, gh).unwrap();
    std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", hub.path().display(), std::env::var("PATH").unwrap());
    let home = hub.path().to_path_buf();
    let run = move |args: &[&str]| {
        let output = project.command(args).env("PATH", &path).env("HUB", &home).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
        (output.status.code().unwrap_or(-1), text)
    };
    (hub, run)
}

#[test]
fn a_pull_request_says_what_changed_how_it_was_checked_and_what_is_missing() {
    let fails_b = r#"case $TIERMATIC_ITEM in *b) echo bad;; *) echo good;; esac > "$TIERMATIC_ITEM""#;
    let config =
        format!("{}goal: Make every file good.\ncommit: Fix {{item}}\nfinal: ['true']\n", ladder(fails_b, fails_b));
    let project = Project::new(&["src/a", "src/b"], &config);
    let (hub, run) = with_github(&project);
    assert_eq!(run(&["up"]).0, 2);

    let (code, text) = run(&["pr", "--dry-run"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("# Make every file good\n"), "{text}");
    assert!(!hub.path().join("args").exists(), "a dry run opened a pull request");
    assert_eq!(project.git(&["ls-remote", "origin", "refs/heads/tiermatic/*"]), "", "a dry run pushed");

    let (code, text) = run(&["pr"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("https://github.example/pull/1"), "{text}");
    let args = std::fs::read_to_string(hub.path().join("args")).unwrap();
    assert!(
        args.contains("--draft") && args.contains("--base\nmain\n") && args.contains("--head\ntiermatic/1\n"),
        "{args}"
    );
    let body = std::fs::read_to_string(hub.path().join("body")).unwrap();
    assert!(body.contains("| `src/a` | `cheap` | 1 |"), "{body}");
    assert!(body.contains("| `src/b` | No worker's change passed the checks |"), "{body}");
    assert!(
        body.contains("only `src/a` is changed") && body.contains("1 of 2 tasks") && body.contains("- `true`"),
        "{body}"
    );
    assert_eq!(project.git(&["log", "-1", "--format=%s", "tiermatic/1"]), "Fix src/a");
    let pushed = project.git(&["ls-remote", "origin", "refs/heads/tiermatic/1"]);
    assert!(pushed.starts_with(&project.git(&["rev-parse", "tiermatic/1"])), "{pushed}");
}

#[test]
fn a_pull_request_never_carries_unpushed_commits() {
    let project = Project::new(&["src/a"], &ladder(GOOD, GOOD));
    let (hub, run) = with_github(&project);
    project.git(&["commit", "-q", "--allow-empty", "-m", "private work"]);
    assert_eq!(run(&["up"]).0, 0);
    let (code, text) = run(&["pr"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("aren't on origin/main"), "{text}");
    assert!(!hub.path().join("args").exists());
    assert_eq!(project.git(&["ls-remote", "origin", "refs/heads/tiermatic/*"]), "");
}

/// Stands in for Claude Code: starts the tool it was given and speaks to it the way Claude Code does.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
cat > prompt.txt; mv prompt.txt "$SEEN/prompt"; echo "$@" > "$SEEN/args"
while [ $# -gt 0 ]; do [ "$1" = --mcp-config ] && server=$2; shift; done
program=$(echo "$server" | sed 's/.*"command":"\([^"]*\)".*/\1/'); socket=$(echo "$server" | sed 's/.*"relay","\([^"]*\)".*/\1/')
ask() {
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
    '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_checks","arguments":{}}}' | "$program" relay "$socket"
}
WORK
echo '{"type":"result","subtype":"success","total_cost_usd":0.01,"result":"None"}'
"#;

fn with_fake_claude(work: &str, check: &str) -> (Project, TempDir) {
    use std::os::unix::fs::PermissionsExt;
    let config = format!(
        r#"
workers: {{ claude: {{ agent: claude }} }}
tasks: {{ for_each: "src/*", prompt: "Fix {{item}}" }}
try_checks: true
accept: [{{ only_changes: "{{item}}" }}, {{ run: {check:?} }}]
escalate: [claude]
limits: {{ tries: 1, attempt_timeout: 3s }}
budget: {{ total: 1, per_task: 0.5 }}
"#
    );
    let (project, bin) = (Project::new(&["src/a"], &config), tempfile::tempdir().unwrap());
    let path = bin.path().join("claude");
    std::fs::write(&path, FAKE_CLAUDE.replace("WORK", work)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (project, bin)
}

fn up_with(project: &Project, bin: &TempDir) -> (i32, String) {
    let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap());
    let output = project.command(&["up"]).env("PATH", path).env("SEEN", bin.path()).output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr),
    )
}

#[test]
fn a_claude_worker_can_try_its_checks_and_fix_what_fails() {
    let work = r#"echo bad > src/a; ask > "$SEEN/first"; grep -q 'failed with exit code 1' "$SEEN/first" && echo good > src/a; ask > "$SEEN/second""#;
    let (project, bin) = with_fake_claude(work, "cat {item}; grep -q good {item}");
    let (code, text) = up_with(&project, &bin);
    let seen = |name: &str| std::fs::read_to_string(bin.path().join(name)).unwrap_or_default();
    assert_eq!(code, 0, "{text}\n{}", seen("first"));
    let first = seen("first");
    assert_eq!(first.lines().count(), 3, "a reply to each request and none to the notification: {first}");
    assert!(first.contains("2025-06-18") && first.contains("run_checks") && first.contains("bad"), "{first}");
    assert!(seen("second").contains("Passed."), "{}", seen("second"));
    assert!(seen("prompt").contains("use the run_checks tool"));
    let args = seen("args");
    assert!(args.contains("--restricted") && args.contains("--allowedTools mcp__tiermatic__run_checks"), "{args}");
    assert!(!args.contains("Bash"), "{args}");
}

#[test]
fn a_check_being_tried_stops_when_its_worker_does() {
    // Run on the worker's change, the check would leave a file behind 5 seconds in. The worker is stopped after 3.
    let (project, bin) = with_fake_claude("echo new > src/a; ask", "grep -q new {item} && sleep 5 && touch MARK");
    let mark = bin.path().join("escaped");
    let config = std::fs::read_to_string(project.path().join("tiermatic.yml")).unwrap();
    project.configure(&config.replace("MARK", &mark.display().to_string()));
    let started = Instant::now();
    let (code, text) = up_with(&project, &bin);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("took longer than 3s"), "{text}");
    std::thread::sleep(Duration::from_secs(7).saturating_sub(started.elapsed()));
    assert!(!mark.exists(), "the check outlived its worker");
}

#[test]
fn waking_does_new_work_once_and_leaves_the_rest() {
    let fails_b = r#"case $TIERMATIC_ITEM in *b) echo bad;; *) echo good;; esac > "$TIERMATIC_ITEM""#;
    let config = ladder(fails_b, fails_b).replace("tasks: { ", "tasks: { skip_if: 'grep -q fine {item}', ");
    let project = Project::new(&["src/a", "src/b", "src/c"], &config);
    let commit = |file: &str, text: &str| {
        std::fs::write(project.path().join(file), text).unwrap();
        project.git(&["add", "src"]);
        project.git(&["commit", "-qm", file]);
    };
    commit("src/c", "fine\n");

    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("Found work: 2 (1 needing none)") && text.contains("1 of 2 tasks accepted"), "{text}");

    assert!(text.contains("Branch tiermatic/1 has 1 accepted"), "{text}");

    // One branch at a time.
    let (code, text) = project.run(&["wake"]);
    assert!(code == 0 && text.contains("Waiting for tiermatic/1 to be merged or deleted"), "{text}");
    assert!(!text.contains("Found work"), "{text}");

    // With the branch thrown away, the files still look undone. Paying for them again would be the bug.
    project.git(&["branch", "-qD", "tiermatic/1"]);
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 0, "{text}");
    let settled = "Nothing to do (1 needing none, 1 already accepted, 1 failed before and unchanged since)";
    assert!(text.contains(settled), "{text}");
    assert!(project.run(&["ps"]).1.contains("Run 1 "), "a check with nothing to do made a run");

    // Changed files and new files are new work, and a different check gives failures another go.
    commit("src/a", "changed\n");
    commit("src/d", "new\n");
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("Found work: 2 (") && text.contains("2 of 2 tasks accepted"), "{text}");
    project.git(&["merge", "-q", "--no-edit", "tiermatic/2"]);
    project.configure(&config.replace("total: 10", "total: 9"));
    let (_, text) = project.run(&["wake"]);
    assert!(text.contains("Nothing to do"), "the budget isn't part of the work: {text}");
    project.configure(&config.replace("grep -q good", "grep -qw good"));
    let (_, text) = project.run(&["wake"]);
    assert!(text.contains("Found work") && text.contains("✗ src/b"), "{text}");
    assert_eq!(project.leftovers(), 0);
}

#[test]
fn waking_needs_a_budget_but_not_a_match() {
    let config = ladder(GOOD, GOOD);
    let project = Project::new(&["other"], &config);
    let (code, text) = project.run(&["wake"]);
    assert_eq!((code, text.contains("Nothing to do")), (0, true), "{text}");
    project.configure(&config.replace("budget: { total: 10, per_task: 1 }", ""));
    let (code, text) = project.run(&["wake", "--at", "02:00"]);
    assert_eq!((code, text.contains("Add a `budget` first")), (1, true), "{text}");
}

/// Starts a waking swarm that writes what it says to a file.
fn asleep(project: &Project, args: &[&str]) -> (std::process::Child, impl Fn(&str)) {
    let said = project.cache.path().join("said");
    let file = std::fs::File::create(&said).unwrap();
    let child = project.command(args).stdout(file.try_clone().unwrap()).stderr(file).spawn().unwrap();
    let wait_for = move |wanted: &str| {
        let started = Instant::now();
        while !std::fs::read_to_string(&said).unwrap().contains(wanted) {
            assert!(started.elapsed() < Duration::from_secs(20), "{}", std::fs::read_to_string(&said).unwrap());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    (child, wait_for)
}

#[test]
fn it_goes_back_to_sleep_and_wakes_again() {
    let project = Project::new(&["src/a"], &ladder(GOOD, GOOD));
    let (mut child, wait_for) = asleep(&project, &["wake", "--every", "1s"]);
    wait_for("1 of 1 tasks accepted");
    wait_for("Waiting for tiermatic/1");
    project.git(&["merge", "-q", "tiermatic/1"]);
    wait_for("Nothing to do (1 already accepted)");
    // A mistake in the file is reported, and doesn't end the loop.
    project.configure("nonsense");
    wait_for("isn't valid");
    project.configure(&ladder(GOOD, GOOD));
    std::fs::write(project.path().join("src/b"), "start\n").unwrap();
    project.git(&["add", "src"]);
    project.git(&["commit", "-qm", "more"]);
    wait_for("Found work: 1 (1 already accepted)");
    wait_for("Run 2 ");
    assert_eq!(project.run(&["down"]).0, 0);
    child.wait().unwrap();
}

#[test]
fn a_sleeping_swarm_can_be_seen_and_stopped_and_leaves_other_commands_alone() {
    let project = Project::new(&["src/a"], &ladder(GOOD, GOOD));
    let (mut child, wait_for) = asleep(&project, &["wake", "--at", "02:00,14:00"]);
    wait_for("Asleep until ");
    assert!(project.run(&["ps"]).1.starts_with("Asleep until "));
    assert!(project.run(&["wake", "--at", "03:00"]).1.contains("already set to wake"));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(project.run(&["down"]).0, 0);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(!project.run(&["ps"]).1.contains("Asleep"));
}

#[test]
fn stopping_a_waking_swarm_stops_its_work_too() {
    let project = Project::new(&["src/a"], &ladder("sleep 60", GOOD));
    let (mut child, wait_for) = asleep(&project, &["wake", "--every", "1h"]);
    wait_for("Run 1 ");
    let started = Instant::now();
    assert_eq!(project.run(&["down"]).0, 0);
    child.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(project.leftovers(), 0);
}

#[test]
fn nohup_keeps_it_going_after_the_terminal_closes() {
    let project = Project::new(&["src/a"], &ladder(GOOD, GOOD));
    let script = format!("trap '' HUP; exec {} wake --at 02:00", env!("CARGO_BIN_EXE_tiermatic"));
    let mut child = Command::new("sh")
        .args(["-c", &script])
        .current_dir(project.path())
        .env("XDG_CACHE_HOME", project.cache.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !project.run(&["ps"]).1.contains("Asleep") {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(50));
    }
    Command::new("kill").args(["-HUP", &child.id().to_string()]).status().unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert!(child.try_wait().unwrap().is_none(), "closing the terminal stopped it");
    assert_eq!(project.run(&["down"]).0, 0);
    child.wait().unwrap();
}

/// Several jobs with the same scripted worker, which finds its prompt in `$TASK`.
fn jobs(jobs: &str, script: &str) -> String {
    let script = format!("TASK=$(sed -n 's/^Your task: //p'); {script}");
    format!(
        r#"
workers: {{ w: {{ agent: command, command: [sh, -c, {script:?}], cost_per_attempt: 0.10, count: 2 }} }}
escalate: [w]
budget: {{ total: 10, per_task: 1 }}
jobs:
{jobs}"#
    )
}

#[test]
fn jobs_run_in_order_and_each_sees_what_the_last_one_did() {
    let config = jobs(
        r#"
  - name: first
    tasks: { for_each: "src/*", prompt: one }
    accept: [{ only_changes: "{item}" }, { run: "grep -q one {item}" }]
    commit: First {item}
  - name: second
    tasks: { for_each: "src/*", prompt: add }
    accept: [{ only_changes: "new/{stem}" }, { run: "grep -q one {item} && grep -q made new/{stem}" }]
  - name: third
    tasks: { for_each: "new/*", prompt: three }
    accept: [{ only_changes: "{item}" }, { run: "grep -q three {item}" }]
title: Three things
final: ["test -e new/a"]
"#,
        "mkdir -p new; echo 'Look here'; case $TASK in add) echo made > \"new/${TIERMATIC_ITEM#src/}\";; *) echo \"$TASK\" >> \"$TIERMATIC_ITEM\";; esac",
    );
    let project = Project::new(&["src/a", "src/b"], &config);
    let (hub, run) = with_github(&project);
    let (code, text) = run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("6 of 6 tasks accepted. Cost: $0.600"), "{text}");
    assert_eq!(project.leftovers(), 0);

    let (_, text) = run(&["ps"]);
    assert!(text.contains("== third · done") && text.contains("new/a"), "{text}");
    let (_, text) = run(&["logs", "src/a"]);
    assert!(text.contains("## first") && text.contains("## second"), "{text}");
    let (_, text) = run(&["notes"]);
    assert!(text.contains("## second\n\n== src/a (w)"), "{text}");
    let (_, text) = run(&["report"]);
    assert!(text.contains("JOB") && text.contains("second"), "{text}");

    let (code, text) = run(&["pr"]);
    assert_eq!(code, 0, "{text}");
    let body = std::fs::read_to_string(hub.path().join("body")).unwrap();
    let place = |wanted: &str| body.find(wanted).unwrap_or_else(|| panic!("no {wanted}: {body}"));
    assert!(place("### first") < place("### second") && place("### second") < place("### third"), "{body}");
    assert!(
        body.contains("6 of 6 tasks") && body.contains("- `test -e new/a`") && !body.contains("Not included"),
        "{body}"
    );
    assert_eq!(project.git(&["show", "tiermatic/1:new/a"]), "made\nthree");
    assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "start\none");
    let log = project.git(&["log", "--format=%s%n%b", "main..tiermatic/1"]);
    assert!(log.contains("First src/a") && log.contains("Tiermatic-Job: second"), "{log}");
    assert_eq!(project.git(&["branch", "--list", "tiermatic/*"]).lines().count(), 1);
}

/// The first job can't do `src/b`. The second needs nothing from it.
fn stumbling(first: &str) -> String {
    let list = format!(
        r#"
  - name: first
    {first}
    tasks: {{ for_each: "src/*", prompt: one }}
    accept: [{{ only_changes: "{{item}}" }}, {{ run: "grep -q one {{item}} && ! grep -q one src/b" }}]
  - name: second
    tasks: {{ for_each: "src/*", prompt: two }}
    accept: [{{ only_changes: "{{item}}" }}, {{ run: "grep -q two {{item}}" }}]
"#
    );
    jobs(&list, r#"echo "$TASK" >> "$TIERMATIC_ITEM""#)
}

#[test]
fn a_failure_is_carried_past_unless_the_job_is_required() {
    let project = Project::new(&["src/a", "src/b"], &stumbling(""));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("3 of 4 tasks accepted"), "{text}");
    assert_eq!(project.run(&["merge"]).0, 0);
    assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "start\none\ntwo");
    assert_eq!(project.git(&["show", "tiermatic/1:src/b"]), "start\ntwo");

    let project = Project::new(&["src/a", "src/b"], &stumbling("required: true"));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("first is required, and 1 of its tasks didn't get done"), "{text}");
    assert!(project.run(&["ps"]).1.contains("== second · not started"));
    assert_eq!(project.run(&["merge"]).0, 0, "what was accepted should still be usable");
    assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "start\none");
}

#[test]
fn a_job_that_reaches_its_cap_leaves_the_rest_and_moves_on() {
    let list = r#"
  - name: first
    budget: { total: 0.20, per_task: 0.10 }
    tasks: { for_each: "src/*", prompt: one }
    accept: [{ only_changes: "{item}" }, { run: "grep -q one {item}" }]
  - name: second
    tasks: { for_each: "src/*", prompt: two }
    accept: [{ only_changes: "{item}" }, { run: "grep -q two {item}" }]
"#;
    let config = jobs(list, r#"echo "$TASK" >> "$TIERMATIC_ITEM""#);
    let project = Project::new(&["src/a", "src/b", "src/c"], &config);
    assert!(!project.run(&["plan"]).1.contains("no job has its own"));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("first reached its budget, so 1 of its tasks"), "{text}");
    assert!(text.contains("5 of 6 tasks accepted. Cost: $0.500"), "{text}");
    assert!(project.run(&["ps"]).1.contains("deferred"));

    project.configure(&config.replace("    budget: { total: 0.20, per_task: 0.10 }\n", ""));
    let (_, text) = project.run(&["plan"]);
    assert!(
        text.contains("no job has its own `budget`") && text.contains("may change by the time it starts"),
        "{text}"
    );
    project.configure(&config.replace("    budget: { total: 0.20", "    required: true\n    budget: { total: 0.20"));
    let (_, text) = project.run(&["up"]);
    assert!(text.contains("first is required, and 1 of its tasks"), "{text}");
}

#[test]
fn a_final_check_follows_the_run_and_names_the_job_it_came_from() {
    let list = r#"
  - name: clean
    tasks: { for_each: "src/*", prompt: one }
    accept: [{ only_changes: "{item}" }, { run: "grep -q one {item}" }]
    final: ["! grep -rq bad src"]
  - name: spoil
    tasks: { for_each: "src/*", prompt: bad }
    accept: [{ only_changes: "{item}" }, { run: "grep -q bad {item}" }]
  - name: never
    tasks: { for_each: "src/*", prompt: three }
    accept: [{ only_changes: "{item}" }, { run: "grep -q three {item}" }]
"#;
    let project = Project::new(&["src/a"], &jobs(list, r#"echo "$TASK" >> "$TIERMATIC_ITEM""#));
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("After spoil, a `final` check, which comes from the job clean, fails"), "{text}");
    assert!(project.run(&["ps"]).1.contains("== never · not started"));
    assert_eq!(project.git(&["show", "tiermatic/1-failed:src/a"]), "start\none\nbad", "the failed work was lost");
    assert_eq!(project.run(&["merge"]).0, 0);
    assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "start\none", "the last good commit was lost");
}

#[test]
fn work_that_only_passes_alone_is_done_again_with_the_reason() {
    let script = r#"IN=$(cat); touch "$XDG_CACHE_HOME/${TIERMATIC_ITEM#src/}"
        until [ -e "$XDG_CACHE_HOME/a" ] && [ -e "$XDG_CACHE_HOME/b" ]; do sleep 0.05; done
        case $IN in *"not with the work accepted since"*) echo "good small";; *) echo "good big";; esac > "$TIERMATIC_ITEM""#;
    let config = ladder(script, script)
        .replace("grep -q good {item}", "grep -q good {item} && [ $(cat src/* | grep -c big) -le 1 ]");
    let project = Project::new(&["src/a", "src/b"], &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("It passes alone, but not with the work accepted since"), "{text}");
    assert_eq!(project.run(&["merge"]).0, 0);
    let both = project.git(&["show", "tiermatic/1:src/a"]) + &project.git(&["show", "tiermatic/1:src/b"]);
    assert!(both.contains("big") && both.contains("small"), "{both}");
}

#[test]
fn bugs_are_planted_again_only_when_the_tested_code_has_changed() {
    // y starts with x but finishes after it. Its own change is the same either way.
    for (x_changes_code, planted_again) in [(false, false), (true, true)] {
        let edit = if x_changes_code { "echo '# more' >> src/double.sh;" } else { "" };
        let script = format!(
            r#"touch "$XDG_CACHE_HOME/$TIERMATIC_ITEM"; until [ -e "$XDG_CACHE_HOME/x" ] && [ -e "$XDG_CACHE_HOME/y" ]; do sleep 0.05; done
               mkdir -p t; echo '[ "$(sh src/double.sh 4)" = 8 ]' > "t/$TIERMATIC_ITEM.sh"
               if [ "$TIERMATIC_ITEM" = x ]; then {edit} :; else sleep 2; fi"#
        );
        let config = format!(
            r#"
workers: {{ w: {{ agent: command, command: [sh, -c, {script:?}], cost_per_attempt: 0.10, count: 2 }} }}
escalate: [w]
budget: {{ total: 10, per_task: 1 }}
tasks: {{ list: [{{ item: x, prompt: p }}, {{ item: y, prompt: p }}] }}
accept: [{{ catches_bugs: {{ in: src/double.sh, run: "sh t/{{item}}.sh" }} }}]
"#
        );
        let project = Project::new(&["other"], &config);
        std::fs::create_dir(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/double.sh"), "echo $(($1 * 2))\n").unwrap();
        project.git(&["add", "src"]);
        project.git(&["commit", "-qm", "double"]);
        let (code, text) = project.run(&["up"]);
        assert_eq!(code, 0, "{text}");
        let line = |name: &str| project.path().join(".tiermatic/runs/1").join(name);
        assert!(
            std::fs::read_to_string(line("line.log")).unwrap().contains("$ sh t/y.sh"),
            "its test should run again"
        );
        assert_eq!(line("line.bugs.log").exists(), planted_again);
    }
}

#[test]
fn nothing_is_spent_when_the_checks_already_pass() {
    // About the item, and already true: skipped.
    let config = ladder(GOOD, GOOD).replace("grep -q good", "grep -q start");
    let project = Project::new(&["src/a"], &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("src/a  its checks already pass") && text.contains("Cost: $0.000"), "{text}");

    // Says nothing about the item: a warning, once, and the work goes ahead.
    let config = ladder(GOOD, GOOD).replace("grep -q good {item}", "echo x >> $HOME/ran");
    let project = Project::new(&["src/a", "src/b", "src/c"], &config);
    let output = project.command(&["up"]).env("HOME", project.cache.path()).output().unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert_eq!(text.matches("the checks can't show whether").count(), 1, "{text}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("3 of 3 tasks accepted"));
}

#[test]
fn a_missing_test_file_means_there_is_work_to_do() {
    // This runner passes when there's nothing to run, which mustn't count as done.
    let config = ladder(r#"echo true > "$TIERMATIC_ITEM.test""#, GOOD)
        .replace("for_each: \"src/*\"", "for_each: \"src/?\"")
        .replace("only_changes: \"{item}\"", "only_changes: \"{item}.test\"")
        .replace("grep -q good {item}", "test ! -e {item}.test || sh {item}.test");
    let project = Project::new(&["src/a"], &config);
    let (code, text) = project.run(&["up"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("doesn't exist yet") && text.contains("1 of 1 tasks accepted"), "{text}");
}

#[test]
fn runs_from_before_there_were_jobs_still_work() {
    let project = Project::new(&["src/a", "src/b"], &ladder(GOOD, GOOD));
    assert_eq!(project.run(&["up"]).0, 0);
    let config = "{\"goal\":\"\",\"workers\":{\"cheap\":{\"agent\":\"command\",\"command\":[\"true\"],\"count\":1,\"cost_per_attempt\":0.1}},\
        \"tasks\":{\"for_each\":\"src/*\",\"prompt\":\"p\"},\"accept\":[{\"run\":\"grep -q good {item}\"}],\"escalate\":[\"cheap\"],\
        \"budget\":{\"total\":1,\"per_task\":0.5},\"final\":[\"grep -q good src/a\"]}";
    // Puts the record back to how the first version wrote it, with the same patches.
    let old = format!(
        "PRAGMA foreign_keys = OFF; UPDATE runs SET config = '{config}';
         CREATE TABLE old (id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER NOT NULL REFERENCES runs(id),
           item TEXT NOT NULL, prompt TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued', tier INTEGER NOT NULL DEFAULT 0,
           tries INTEGER NOT NULL DEFAULT 0, errors INTEGER NOT NULL DEFAULT 0, feedback TEXT, accepted_by TEXT,
           UNIQUE (run_id, item));
         INSERT INTO old SELECT id, 1, item, prompt, state, tier, tries, errors, feedback, accepted_by FROM tasks;
         DROP TABLE tasks; ALTER TABLE old RENAME TO tasks; DROP TABLE stages; DROP TABLE settled;
         ALTER TABLE runs DROP COLUMN failed_branch;
         ALTER TABLE runs DROP COLUMN by_wake; ALTER TABLE runs DROP COLUMN merged; ALTER TABLE attempts DROP COLUMN base; PRAGMA user_version = 0;"
    );
    rusqlite::Connection::open(project.path().join(".tiermatic/state.db")).unwrap().execute_batch(&old).unwrap();
    project.git(&["update-ref", "-d", "refs/tiermatic-runs/1"]);

    let (_, text) = project.run(&["ps"]);
    assert!(text.contains("2 accepted") && text.contains("$0.20 charged"), "{text}");
    let (code, text) = project.run(&["merge"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(project.git(&["diff", "--name-only", "main", "tiermatic/1"]), "src/a\nsrc/b");
    assert_eq!(project.run(&["up"]).0, 0, "a new run should work beside the old one");
}

/// Two jobs whose worker notes each time it's paid, and adds a line that must appear exactly once.
fn counted() -> String {
    let list = r#"
  - name: first
    tasks: { for_each: "src/*", prompt: one }
    accept: [{ only_changes: "{item}" }, { run: "grep -q one {item}" }]
    final: ["true"]
  - name: second
    tasks: { for_each: "src/*", prompt: two }
    accept: [{ only_changes: "{item}" }, { run: "grep -q two {item}" }]
"#;
    let script = r#"echo "$TASK $TIERMATIC_ITEM" >> "$XDG_CACHE_HOME/paid"; echo "$TASK" >> "$TIERMATIC_ITEM""#;
    jobs(list, script).replace("count: 2", "count: 1")
}

#[test]
fn a_crash_at_any_point_loses_nothing_that_was_paid_for() {
    std::thread::scope(|scope| {
        for point in ["opened", "made", "passed", "held", "landed", "finals"] {
            scope.spawn(move || {
                let project = Project::new(&["src/a", "src/b"], &counted());
                let crash = |args: &[&str]| {
                    let output = project.command(args).env("TIERMATIC_CRASH_AT", point).output().unwrap();
                    assert_eq!(output.status.code(), None, "{point}: it didn't crash");
                };
                crash(&["up"]);
                if point != "held" && point != "opened" {
                    crash(&["up", "--resume"]);
                }
                let (code, text) = project.run(&["up", "--resume"]);
                assert_eq!(code, 0, "{point}: {text}");
                assert!(text.contains("4 of 4 tasks accepted. Cost: $0.400"), "{point}: {text}");
                let paid = std::fs::read_to_string(project.cache.path().join("paid")).unwrap();
                assert_eq!(paid.lines().count(), 4, "{point}: paid twice: {paid}");
                assert_eq!(project.run(&["merge"]).0, 0, "{point}");
                for file in ["a", "b"] {
                    assert_eq!(
                        project.git(&["show", &format!("tiermatic/1:src/{file}")]),
                        "start\none\ntwo",
                        "{point}"
                    );
                }
                assert_eq!(project.git(&["rev-list", "--count", "main..tiermatic/1"]), "4", "{point}");
            });
        }
    });
}

#[test]
fn stopping_during_the_checks_keeps_the_work() {
    let script = r#"echo x >> "$XDG_CACHE_HOME/paid"; echo good > "$TIERMATIC_ITEM""#;
    let slow = "grep -q good {item} && touch $HOME/checking && { test -e $HOME/go || sleep 30; }";
    let project = Project::new(&["src/a"], &ladder(script, script).replace("grep -q good {item}", slow));
    let home = project.cache.path();
    let mut up = project.command(&["up"]).env("HOME", home).spawn().unwrap();
    let started = Instant::now();
    while !home.join("checking").exists() {
        assert!(started.elapsed() < Duration::from_secs(20), "the check never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(project.run(&["down"]).0, 0);
    up.wait().unwrap();
    assert!(project.run(&["ps"]).1.contains("1 to check"));
    std::fs::write(home.join("go"), "").unwrap();
    let output = project.command(&["up", "--resume"]).env("HOME", home).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    assert_eq!(std::fs::read_to_string(home.join("paid")).unwrap(), "x\n");
}

#[test]
fn failed_tasks_are_retried_only_when_asked_and_by_the_best_worker() {
    let cheap = r#"echo cheap >> "$XDG_CACHE_HOME/who"; echo bad > "$TIERMATIC_ITEM""#;
    let senior = r#"IN=$(cat); echo senior >> "$XDG_CACHE_HOME/who"; [ -e "$XDG_CACHE_HOME/ready" ] || { echo bad > "$TIERMATIC_ITEM"; exit; }
        case $IN in *"earlier attempt was turned down"*) echo good > "$TIERMATIC_ITEM";; esac"#;
    // Two tries use up everything a task may spend.
    let config = ladder(cheap, senior).replace("per_task: 1", "per_task: 0.60");
    let project = Project::new(&["src/a", "src/b"], &config);
    assert_eq!(project.run(&["up"]).0, 2);
    let (code, text) = project.run(&["up", "--resume"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("2 of its tasks didn't get done") && text.contains("--retry-failed"), "{text}");
    let who = project.cache.path().join("who");
    std::fs::write(&who, "").unwrap();

    std::fs::write(project.cache.path().join("ready"), "").unwrap();
    let (code, text) = project.run(&["up", "--resume", "--retry-failed"]);
    assert_eq!(code, 0, "{text}");
    let said = text.find("the failed ones with senior. This can cost up to $1.20 more").expect(&text);
    assert!(said < text.find("✓").unwrap(), "{text}");
    assert_eq!(std::fs::read_to_string(&who).unwrap(), "senior\nsenior\n");
    assert!(project.run(&["up", "--resume", "--retry-failed"]).1.contains("no failed tasks"));
}

#[test]
fn a_retry_needs_money_and_goes_after_the_jobs_that_have_finished() {
    let config = stumbling("").replace("total: 10, per_task: 1", "total: 0.40, per_task: 0.10");
    let project = Project::new(&["src/a", "src/b"], &config);
    assert_eq!(project.run(&["up"]).0, 2);
    assert_eq!(project.run(&["merge"]).0, 0);
    let (code, text) = project.run(&["up", "--resume", "--retry-failed"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("used its $0.40 budget") && text.contains("--budget 0.50"), "{text}");
    let (code, text) = project.run(&["up", "--resume", "--retry-failed", "--budget", "0.50"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("up to $0.10 more") && text.contains("== first (retry)"), "{text}");
    assert_eq!(project.git(&["rev-list", "--count", "main..tiermatic/1"]), "3", "the branch moved");
}

#[test]
fn a_required_job_can_be_unblocked_by_a_retry() {
    let config =
        stumbling("required: true").replace("! grep -q one src/b", "{ test -e $HOME/ready || ! grep -q one src/b; }");
    let project = Project::new(&["src/a", "src/b"], &config);
    let home = project.cache.path();
    let run = |args: &[&str]| {
        let output = project.command(args).env("HOME", home).output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr),
        )
    };
    assert_eq!(run(&["up"]).0, Some(2));
    let (code, text) = run(&["up", "--resume"]);
    assert!(code == Some(1) && text.contains("first is required"), "{text}");
    std::fs::write(home.join("ready"), "").unwrap();
    let (code, text) = run(&["up", "--resume", "--retry-failed"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("4 of 4 tasks accepted"), "{text}");
}

#[test]
fn a_failed_final_check_can_be_tried_again_for_nothing() {
    let project = Project::new(
        &["src/a", "src/b"],
        &counted().replace(r#"final: ["true"]"#, r#"final: ["test -e $HOME/ready"]"#),
    );
    let run = |args: &[&str]| project.command(args).env("HOME", project.cache.path()).output().unwrap();
    assert_eq!(run(&["up"]).status.code(), Some(2));
    std::fs::write(project.cache.path().join("ready"), "").unwrap();
    let output = run(&["up", "--resume"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && text.contains("4 of 4 tasks accepted. Cost: $0.400"), "{text}");
}

#[test]
fn waking_notices_every_way_of_merging() {
    let ways: [(&str, &[&[&str]]); 4] = [
        ("merge", &[&["merge", "-q", "--no-ff", "--no-edit", "tiermatic/1"]]),
        ("squash", &[&["merge", "-q", "--squash", "tiermatic/1"], &["commit", "-qm", "Squashed"]]),
        ("rebase", &[&["commit", "-q", "--allow-empty", "-m", "Other"], &["cherry-pick", "main~1..tiermatic/1"]]),
        ("delete", &[&["branch", "-D", "tiermatic/1"]]),
    ];
    std::thread::scope(|scope| {
        for (way, commands) in ways {
            scope.spawn(move || {
                let project = Project::new(&["src/a", "src/b"], &ladder(GOOD, GOOD));
                assert_eq!(project.run(&["wake"]).0, 0, "{way}");
                // Being on the branch isn't having merged it.
                project.git(&["checkout", "-q", "tiermatic/1"]);
                assert!(project.run(&["wake"]).1.contains("Waiting for tiermatic/1"), "{way}");
                project.git(&["checkout", "-q", "main"]);
                for command in commands {
                    project.git(command);
                }
                // Later work on the same lines makes a squash hard to recognise by looking at the files.
                std::fs::write(project.path().join("src/a"), "changed since\n").unwrap();
                project.git(&["commit", "-qam", "Later"]);
                let (code, text) = project.run(&["wake"]);
                assert_eq!(code, 0, "{way}: {text}");
                assert!(text.contains("Found work: 1 (1 already accepted)"), "{way}: {text}");
                assert!(project.git(&["branch", "--list", "tiermatic/2"]).contains("tiermatic/2"), "{way}");
            });
        }
    });
}

#[test]
fn half_a_branch_is_not_merged() {
    let project = Project::new(&["src/a", "src/b"], &ladder(GOOD, GOOD));
    assert_eq!(project.run(&["wake"]).0, 0);
    project.git(&["cherry-pick", "tiermatic/1~1"]);
    assert!(project.run(&["wake"]).1.contains("Waiting for tiermatic/1"));
}

#[test]
fn waking_knows_work_by_what_it_is_and_not_by_its_job() {
    let project = Project::new(&["src/a", "src/b"], &counted());
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("first: Found work: 2") && text.contains("4 of 4 tasks accepted"), "{text}");
    project.git(&["merge", "-q", "tiermatic/1"]);
    project.configure(&counted().replace("name: first", "name: renamed"));
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("renamed: Nothing to do (2 already accepted)"), "{text}");
    assert!(text.contains("second: Nothing to do (2 already accepted)"), "{text}");
    assert!(project.run(&["ps"]).1.contains("Run 1 "), "a check with nothing to do made a run");

    // Only the job with something new does anything.
    project.configure(&counted().replace("prompt: two", "prompt: three").replace("grep -q two", "grep -q three"));
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("first: Nothing to do") && text.contains("2 of 2 tasks accepted. Cost: $0.200"), "{text}");
    assert!(project.run(&["ps"]).1.contains("== first · nothing to do"));
}

#[test]
fn waking_picks_up_what_a_cap_left_behind() {
    let list = r#"
  - name: first
    budget: { total: 0.20, per_task: 0.10 }
    tasks: { for_each: "src/*", prompt: one }
    accept: [{ only_changes: "{item}" }, { run: "grep -q one {item}" }]
"#;
    let project = Project::new(&["src/a", "src/b", "src/c"], &jobs(list, r#"echo "$TASK" >> "$TIERMATIC_ITEM""#));
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("1 of its tasks are left") && text.contains("Branch tiermatic/1"), "{text}");
    project.git(&["merge", "-q", "tiermatic/1"]);
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("Found work: 1 (2 already accepted)") && text.contains("1 of 1 tasks accepted"), "{text}");
}

#[test]
fn waking_finishes_what_a_crash_interrupted() {
    std::thread::scope(|scope| {
        for point in ["made", "landed", "finals"] {
            scope.spawn(move || {
                let project = Project::new(&["src/a", "src/b"], &counted());
                let output = project.command(&["wake"]).env("TIERMATIC_CRASH_AT", point).output().unwrap();
                assert_eq!(output.status.code(), None, "{point}: it didn't crash");
                let (code, text) = project.run(&["wake"]);
                assert_eq!(code, 0, "{point}: {text}");
                assert!(text.contains("Carrying on with run 1") && text.contains("Cost: $0.400"), "{point}: {text}");
                let paid = std::fs::read_to_string(project.cache.path().join("paid")).unwrap();
                assert_eq!(paid.lines().count(), 4, "{point}: paid twice: {paid}");
                assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "start\none\ntwo", "{point}");
            });
        }
    });
}

#[test]
fn waking_waits_for_work_that_failed_a_final_check_to_be_looked_at() {
    let config = counted().replace(r#"final: ["true"]"#, r#"final: ["! grep -rq two src"]"#);
    let project = Project::new(&["src/a"], &config);
    let (code, text) = project.run(&["wake"]);
    assert_eq!(code, 2, "{text}");
    assert_eq!(project.git(&["show", "tiermatic/1:src/a"]), "start\none");
    project.git(&["merge", "-q", "tiermatic/1"]);
    assert!(project.run(&["wake"]).1.contains("Waiting for tiermatic/1-failed"));
    project.git(&["branch", "-qD", "tiermatic/1-failed"]);
    let (_, text) = project.run(&["wake"]);
    assert!(text.contains("second: Nothing to do (1 already accepted)"), "it would pay for this every night: {text}");

    // The same when there are no jobs, and the check runs on everything together.
    let project = Project::new(&["src/a"], &(ladder(GOOD, GOOD) + "\nfinal: [\"false\"]"));
    let (code, text) = project.run(&["wake"]);
    assert!(code != 0 && text.contains("The work is on tiermatic/1-failed"), "{text}");
    assert!(project.run(&["wake"]).1.contains("Waiting for tiermatic/1-failed"));
}

#[test]
fn work_added_to_a_run_that_wake_started_gets_a_branch_too() {
    for merged_first in [true, false] {
        let script = r#"case $TIERMATIC_ITEM in *b) test -e "$XDG_CACHE_HOME/ready" || exit 0;; esac; echo good > "$TIERMATIC_ITEM""#;
        let project = Project::new(&["src/a", "src/b"], &ladder(script, script));
        assert_eq!(project.run(&["wake"]).0, 2);
        if merged_first {
            project.git(&["merge", "-q", "tiermatic/1"]);
        }
        std::fs::write(project.cache.path().join("ready"), "").unwrap();
        let (code, text) = project.run(&["up", "--resume", "--retry-failed"]);
        assert!(code == 0 && text.contains("Combine the accepted work with `tiermatic merge`"), "{text}");
        let (code, text) = project.run(&["wake"]);
        assert!(code == 0 && text.contains("Branch tiermatic/1-2 has 2 accepted"), "{text}");
        assert!(project.run(&["wake"]).1.contains("Waiting for tiermatic/1-2"));
        project.git(&["merge", "-q", "tiermatic/1-2"]);
        assert!(project.run(&["wake"]).1.contains("Nothing to do (2 already accepted)"));
    }
}
