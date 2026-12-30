//! Decides whether an attempt is accepted. Checks run in a fresh checkout holding only the
//! patch, so a worker can't pass by changing anything outside it.

use crate::bugs;
use crate::config::{CatchesBugs, Config, OneOrMany};
use crate::git::{self, Change, Repo};
use crate::item;
use crate::plan;
use crate::process::{self, Files, Outcome};
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// How much of a failing check's output goes back to the next worker.
const FEEDBACK_BYTES: u64 = 4000;

const BASIC_ENV: [&str; 13] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TERM",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "SSL_CERT_FILE",
];

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Passed,
    Failed(String),
    Cancelled,
}

/// Rules that only need the list of changes.
pub fn paths(config: &Config, item: &str, change: &Change) -> Result<Verdict> {
    if change.paths.is_empty() {
        return Ok(Verdict::Failed("The worker didn't change any files.".into()));
    }
    if !change.links.is_empty() {
        return Ok(Verdict::Failed(format!("Links and submodules aren't accepted: {}", listed(&change.links))));
    }
    if let Some(allowed) = plan::allowed(config, item)? {
        let outside: Vec<_> = change.paths.iter().filter(|path| !allowed.is_match(path)).cloned().collect();
        if !outside.is_empty() {
            return Ok(Verdict::Failed(format!("Changed files outside the task: {}", listed(&outside))));
        }
    }
    for text in config.accept.iter().filter_map(|rule| rule.no_new.as_ref()).flat_map(OneOrMany::to_vec) {
        if added(&change.patch, &text) > 0 {
            return Ok(Verdict::Failed(format!("The change adds `{text}`, which isn't allowed.")));
        }
    }
    Ok(Verdict::Passed)
}

/// How many more times `text` appears after a change. Moving an existing one doesn't count.
fn added(patch: &[u8], text: &str) -> isize {
    let patch = String::from_utf8_lossy(patch);
    let mut in_body = false;
    let mut total = 0;
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            in_body = false;
        } else if line.starts_with("@@") {
            in_body = true;
        } else if in_body {
            let count = line.matches(text).count() as isize;
            total += match line.as_bytes().first() {
                Some(b'+') => count,
                Some(b'-') => -count,
                _ => 0,
            };
        }
    }
    total
}

fn listed(paths: &[String]) -> String {
    let more = paths.len().saturating_sub(10);
    let shown = paths.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
    if more > 0 { format!("{shown} and {more} more") } else { shown }
}

/// Apply the patch to a fresh checkout and run every check there.
#[allow(clippy::too_many_arguments)]
pub fn in_fresh_checkout(
    repo: &Repo,
    config: &Config,
    base: &str,
    item: &str,
    patch: &Path,
    changed: &[String],
    checkout: &Path,
    log: &Path,
    cancel: &AtomicBool,
) -> Result<Verdict> {
    repo.checkout(base, checkout)?;
    if !git::apply(checkout, patch)? {
        return Ok(Verdict::Failed("The change doesn't apply to a clean checkout.".into()));
    }
    let setup: Vec<_> = config.setup.iter().map(String::as_str).collect();
    match commands(config, &setup, item, checkout, log, cancel)? {
        Verdict::Passed => {}
        other => return Ok(other),
    }
    match tidy(repo, config, base, item, patch, changed, checkout, log, cancel)? {
        Verdict::Passed => rules(config, item, checkout, log, true, cancel),
        other => Ok(other),
    }
}

/// Run the formatter on the files the worker changed and store the result as the new patch.
/// It runs here rather than in the worker's copy, where its settings could have been altered.
#[allow(clippy::too_many_arguments)]
fn tidy(
    repo: &Repo,
    config: &Config,
    base: &str,
    item: &str,
    patch: &Path,
    changed: &[String],
    checkout: &Path,
    log: &Path,
    cancel: &AtomicBool,
) -> Result<Verdict> {
    let commands = config.format_commands();
    let files: Vec<_> = changed.iter().filter(|path| checkout.join(path).is_file()).map(|p| format!("./{p}")).collect();
    if commands.is_empty() || files.is_empty() {
        return Ok(Verdict::Passed);
    }
    for command in commands {
        note(log, &format!("\n$ {}\n", command.replace("{changed}", &files.join(" "))))?;
        let script = command.replace("{changed}", "\"$@\"");
        match shell(config, &script, item, &files, checkout, log, config.check_timeout()?, cancel)? {
            Outcome::Exited(0) => {}
            Outcome::Cancelled => return Ok(Verdict::Cancelled),
            // Not the worker's fault, and it would fail every worker in turn.
            Outcome::Exited(126 | 127) => {
                bail!("The formatter `{command}` can't run: {}", process::tail(log, 300))
            }
            _ => {
                let output = process::tail(log, FEEDBACK_BYTES);
                return Ok(Verdict::Failed(format!("The formatter couldn't read the change\n\n{output}")));
            }
        }
    }
    let tree = repo.snapshot_of(checkout, base, &checkout.with_extension("index"), changed)?;
    let change = repo.change(base, &tree)?;
    std::fs::write(patch, &change.patch)?;
    paths(config, item, &change)
}

/// Every rule that needs to run something, in the order they're written. Without `plant`, tests have to pass but
/// aren't tested against bugs.
pub fn rules(config: &Config, item: &str, dir: &Path, log: &Path, plant: bool, cancel: &AtomicBool) -> Result<Verdict> {
    for rule in &config.accept {
        let verdict = if let Some(run) = &rule.run {
            commands(config, &[run], item, dir, log, cancel)?
        } else if let Some(bugs) = &rule.catches_bugs {
            if plant {
                catches_bugs(config, bugs, item, dir, log, cancel)?
            } else {
                commands(config, &[&bugs.run], item, dir, log, cancel)?
            }
        } else {
            continue;
        };
        if verdict != Verdict::Passed {
            return Ok(verdict);
        }
    }
    Ok(Verdict::Passed)
}

/// What the checks say before anyone has done any work.
#[derive(Debug, PartialEq)]
pub enum Before {
    /// Something fails, so passing later will mean something.
    Needed,
    /// Everything passes, including checks of this very item.
    Done,
    /// Everything passes, but that says nothing about this item. Holds the reason.
    CannotTell(&'static str),
    Cancelled,
}

/// Tries the checks on the unchanged code. `shared` runs those that don't mention the item, whose answer is the same
/// for every task.
pub fn before(
    config: &Config,
    item: &str,
    dir: &Path,
    log: &Path,
    shared: impl FnOnce(&[&str]) -> Result<Verdict>,
    cancel: &AtomicBool,
) -> Result<Before> {
    let names_item = |command: &&str| ["{item}", "{dir}", "{stem}", "{ext}"].iter().any(|part| command.contains(part));
    let run: Vec<&str> = config.accept.iter().filter_map(|rule| rule.run.as_deref()).collect();
    let (own, general): (Vec<&str>, Vec<&str>) = run.into_iter().partition(names_item);
    let bugs: Vec<_> = config.accept.iter().filter_map(|rule| rule.catches_bugs.as_ref()).collect();
    if own.is_empty() && general.is_empty() && bugs.is_empty() {
        return Ok(Before::CannotTell("no check runs anything"));
    }

    // A file the task is meant to create, such as a test. While it's missing the work can't be done already, whatever
    // the checks say, and planting bugs would prove nothing.
    let plain = |path: &String| !item::text(path, "x").contains(['*', '?', '[', '{']);
    let expected = config.allowed_paths().unwrap_or_default().into_iter().filter(plain);
    let missing = expected.map(|path| item::text(&path, item)).any(|path| !dir.join(path).exists());
    if missing && !bugs.is_empty() {
        return Ok(Before::Needed);
    }

    let mut verdict = commands(config, &own, item, dir, log, cancel)?;
    if verdict == Verdict::Passed && !general.is_empty() {
        verdict = shared(&general)?;
    }
    if !missing {
        for rule in &bugs {
            if verdict == Verdict::Passed {
                verdict = catches_bugs(config, rule, item, dir, log, cancel)?;
            }
        }
    }
    Ok(match verdict {
        Verdict::Failed(_) => Before::Needed,
        Verdict::Cancelled => Before::Cancelled,
        Verdict::Passed if missing => {
            Before::CannotTell("they pass even though the file they should be about doesn't exist yet")
        }
        Verdict::Passed if own.is_empty() && bugs.is_empty() => Before::CannotTell("they pass before any work is done"),
        Verdict::Passed => Before::Done,
    })
}

/// Run shell commands in order, stopping at the first failure.
pub fn commands(
    config: &Config,
    scripts: &[&str],
    item: &str,
    dir: &Path,
    log: &Path,
    cancel: &AtomicBool,
) -> Result<Verdict> {
    for script in scripts {
        let shown = item::text(script, item);
        note(log, &format!("\n$ {shown}\n"))?;
        let start = std::fs::metadata(log)?.len();
        let problem = match shell(config, script, item, &[], dir, log, config.check_timeout()?, cancel)? {
            Outcome::Exited(0) => continue,
            Outcome::Exited(code) => format!("`{shown}` failed with exit code {code}"),
            Outcome::TimedOut => format!("`{shown}` took longer than {}", config.limits.check_timeout),
            Outcome::Cancelled => return Ok(Verdict::Cancelled),
        };
        let written = std::fs::metadata(log)?.len().saturating_sub(start);
        let output = process::tail(log, written.min(FEEDBACK_BYTES));
        return Ok(Verdict::Failed(if output.is_empty() { problem } else { format!("{problem}\n\n{output}") }));
    }
    Ok(Verdict::Passed)
}

fn note(log: &Path, text: &str) -> Result<()> {
    Ok(std::fs::File::options().create(true).append(true).open(log)?.write_all(text.as_bytes())?)
}

/// Run one command with a small, known environment. `args` become `$@`.
#[allow(clippy::too_many_arguments)]
pub fn shell(
    config: &Config,
    script: &str,
    item: &str,
    args: &[String],
    dir: &Path,
    log: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Outcome> {
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(item::shell(script)).arg("sh").args(args).current_dir(dir).env_clear();
    for name in BASIC_ENV.iter().copied().chain(config.pass_env.iter().map(String::as_str)) {
        if let Some(value) = std::env::var_os(name) {
            shell.env(name, value);
        }
    }
    shell.env("CI", "1").envs(item::env(item));
    process::run(shell, Files { stdin: None, stdout: log, stderr: log }, timeout, cancel)
}

fn catches_bugs(
    config: &Config,
    rule: &CatchesBugs,
    item: &str,
    dir: &Path,
    log: &Path,
    cancel: &AtomicBool,
) -> Result<Verdict> {
    let started = Instant::now();
    match commands(config, &[&rule.run], item, dir, log, cancel)? {
        Verdict::Passed => {}
        other => return Ok(other),
    }
    // A broken loop may never end. That counts as noticed, but it shouldn't take the full check time.
    let timeout = (started.elapsed() * 5).max(Duration::from_secs(5)).min(config.check_timeout()?);

    let name = item::text(&rule.file, item);
    let path = dir.join(&name);
    let source = std::fs::read_to_string(&path).with_context(|| format!("Couldn't read {name} to test the tests"))?;
    let noisy = log.with_extension("bugs.log");
    // Some(true) when the tests noticed, None when we were told to stop.
    let notices = |broken: &str| -> Result<Option<bool>> {
        std::fs::write(&path, broken)?;
        let outcome = shell(config, &rule.run, item, &[], dir, &noisy, timeout, cancel);
        std::fs::write(&path, &source)?;
        Ok(match outcome? {
            Outcome::Cancelled => None,
            outcome => Some(outcome != Outcome::Exited(0)),
        })
    };

    match notices("")? {
        None => return Ok(Verdict::Cancelled),
        Some(false) => {
            let why = format!("The tests still pass when {name} is empty, so they don't test it.");
            return Ok(Verdict::Failed(why));
        }
        Some(true) => {}
    }
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    let mut problems = Vec::new();
    for (kind, planted) in bugs::plant_all(&source, extension) {
        let mut missed = Vec::new();
        for bug in &planted {
            match notices(&bug.source)? {
                None => return Ok(Verdict::Cancelled),
                Some(true) => {}
                Some(false) => missed.push(bug.to_string()),
            }
        }
        let caught = planted.len() - missed.len();
        let list = missed.join("\n");
        note(log, &format!("\nCaught {caught} of {} {kind} bugs put in {name}. Missed:\n{list}\n", planted.len()))?;
        // A tougher bug sometimes makes no difference to what the code does, so one miss is always allowed.
        let excused = kind == "tougher" && missed.len() <= 1;
        if !excused && caught * 100 < planted.len() * usize::from(rule.at_least) {
            problems.push(format!(
                "The tests caught {caught} of {} {kind} bugs put in {name}. They need to catch {}%.\n\nThey still passed with:\n{list}",
                planted.len(),
                rule.at_least
            ));
        }
    }
    if !problems.is_empty() {
        return Ok(Verdict::Failed(problems.join("\n\n")));
    }
    Ok(Verdict::Passed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_text_a_change_adds() {
        let patch = |body: &str| format!("diff --git a/noqa b/noqa\n--- a/noqa\n+++ b/noqa\n@@ -1 +1 @@\n{body}\n");
        assert_eq!(added(patch("+x = 1  # noqa").as_bytes(), "noqa"), 1);
        assert_eq!(added(patch("-x = 1  # noqa\n+y = 1  # noqa").as_bytes(), "noqa"), 0);
        assert_eq!(added(patch(" x = 1  # noqa").as_bytes(), "noqa"), 0);
    }
}
