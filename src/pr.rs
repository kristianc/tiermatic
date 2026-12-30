//! Pushes a run's branch and opens a pull request with GitHub's `gh`.

use crate::git::Repo;
use crate::item;
use crate::store::{Run, Stage, Store, Task};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

/// Longer lists are folded away, so the checks stay in view.
const FOLD_AFTER: usize = 15;

pub fn title(run: &Run) -> String {
    let goal = run.project.goal.lines().next().unwrap_or_default().trim().trim_end_matches('.');
    match &run.project.title {
        Some(title) => title.trim().into(),
        None if !goal.is_empty() => goal.chars().take(100).collect(),
        None if run.project.is_ordered() => {
            run.project.jobs.iter().map(|job| job.name.as_str()).collect::<Vec<_>>().join(", ")
        }
        None => format!("Tiermatic run {}", run.id),
    }
}

/// The tasks whose changes are on the branch.
pub fn included(repo: &Repo, store: &Store, run: &Run, branch: &str) -> Result<HashSet<i64>> {
    let tasks = store.tasks(run.id)?;
    // Branches made before there was a merge queue are only linked to their tasks by name.
    let by_name = repo.merged_items(&run.base, branch)?;
    let mut included = HashSet::new();
    for task in tasks {
        let on = match &task.commit {
            Some(commit) => repo.is_ancestor(commit, &format!("refs/heads/{branch}"))?,
            None => by_name.contains(&task.item),
        };
        if on {
            included.insert(task.id);
        }
    }
    Ok(included)
}

pub fn body(run: &Run, stages: &[Stage], tasks: &[Task], included: &HashSet<i64>) -> String {
    let mut text = String::new();
    let wanted: Vec<_> = tasks.iter().filter(|t| t.state != "skipped").collect();
    if !run.project.goal.trim().is_empty() {
        let _ = writeln!(text, "**Goal:** {}\n", run.project.goal.trim());
    }
    let _ = writeln!(text, "This completes {} of {} tasks.\n", included.len(), wanted.len());

    let jobs = || {
        stages.iter().map(|stage| (stage, wanted.iter().filter(|t| t.stage == stage.id).copied().collect::<Vec<_>>()))
    };
    let heading =
        |stage: &Stage| if stage.job.name.is_empty() { String::new() } else { format!("### {}\n\n", stage.job.name) };
    text += "## Changes\n\n";
    for (stage, tasks) in jobs() {
        let done: Vec<_> = tasks.iter().filter(|t| included.contains(&t.id)).collect();
        if done.is_empty() {
            continue;
        }
        let rows = done.iter().map(|task| {
            let name = task.accepted_by.as_deref().unwrap_or_default();
            let model = stage.job.config.workers.get(name).and_then(|w| w.model.as_deref()).unwrap_or(name);
            format!("| {} | {} | {} |", code(&task.item), code(model), task.attempts)
        });
        text += &heading(stage);
        text += &fold(done.len(), "| For | Written by | Attempts |\n|---|---|---|", rows);
        text += "\n";
    }

    text +=
        "## Checks\n\nEach change passed its checks in a clean checkout, and again on top of any work accepted since.";
    text += "\n\n";
    for (stage, tasks) in jobs() {
        if let Some(first) = tasks.iter().find(|t| included.contains(&t.id)) {
            text += &heading(stage);
            let _ = writeln!(text, "For {}, they were:\n", code(&first.item));
            for check in stage.job.config.checks() {
                let _ = writeln!(text, "- {}", item::text(&check, &first.item));
            }
            text += "\n";
        }
    }
    let mut finals: Vec<&String> = Vec::new();
    let reached = stages.iter().filter(|stage| stage.status != "waiting" && stage.status != "broken");
    for check in reached.flat_map(|stage| &stage.job.config.final_checks).chain(&run.project.final_checks) {
        if !finals.contains(&check) {
            finals.push(check);
        }
    }
    if !finals.is_empty() {
        text += "The combined changes also passed:\n\n";
        for check in finals {
            let _ = writeln!(text, "- {}", code(&item::text(check, "")));
        }
        text += "\n";
    }

    let mut missing = String::new();
    for (stage, tasks) in jobs() {
        let tasks: Vec<_> = tasks.iter().filter(|t| !included.contains(&t.id)).collect();
        let rows = tasks.iter().map(|task| {
            let why = match task.state.as_str() {
                "accepted" if stage.status == "broken" => "The combined work failed a `final` check",
                "accepted" => "Passed alone, but not with the other changes",
                "failed" => "No worker's change passed the checks",
                "deferred" => "Left for later, because the job reached its budget",
                _ => "Not finished",
            };
            format!("| {} | {why} |", code(&task.item))
        });
        if !tasks.is_empty() {
            missing += &heading(stage);
            missing += &fold(tasks.len(), "| For | Why |\n|---|---|", rows);
            missing += "\n";
        } else if stage.status == "waiting" {
            missing += &heading(stage);
            missing += "Not started.\n\n";
        }
    }
    if !missing.is_empty() {
        text += "## Not included\n\n";
        text += &missing;
    }
    text += "Written by AI models and checked by Tiermatic. Passing the checks doesn't replace a review.\n";
    text
}

fn fold(count: usize, heading: &str, rows: impl Iterator<Item = String>) -> String {
    let table = format!("{heading}\n{}\n", rows.collect::<Vec<_>>().join("\n"));
    if count > FOLD_AFTER {
        format!("<details>\n<summary>{count} files or folders</summary>\n\n{table}\n</details>\n")
    } else {
        table
    }
}

/// Inline code that can't end early, break a table or mention someone.
fn code(text: &str) -> String {
    let text = text.replace('`', "'").replace('|', "\\|").replace(['\n', '\r'], " ");
    format!("`{text}`")
}

fn gh(repo: &Repo, args: &[&str]) -> Command {
    let mut command = Command::new("gh");
    command.current_dir(&repo.root).env("GH_PROMPT_DISABLED", "1").args(args);
    command
}

pub fn default_base(repo: &Repo) -> Result<String> {
    let output = gh(repo, &["repo", "view", "--json", "defaultBranchRef", "--jq", ".defaultBranchRef.name"])
        .output()
        .context("Install GitHub's `gh` and run `gh auth login` first")?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || name.is_empty() {
        bail!("Couldn't look up the GitHub repository. gh: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(name)
}

/// Opens the pull request and returns its address.
pub fn open(repo: &Repo, branch: &str, base: &str, title: &str, body: &str, ready: bool) -> Result<String> {
    let mut command =
        gh(repo, &["pr", "create", "--head", branch, "--base", base, "--title", title, "--body-file", "-"]);
    if !ready {
        command.arg("--draft");
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    child.stdin.take().context("gh has no input")?.write_all(body.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "The branch {branch} was pushed, but the pull request wasn't opened. gh: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}
