//! Everything that touches Git. The user's checkout, index and branches are never modified,
//! apart from `publish`, which creates one new branch. `hold` adds a private ref that isn't a branch.

use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Marks which task a commit came from.
pub const TASK_TRAILER: &str = "Tiermatic-Task";

#[derive(Clone)]
pub struct Repo {
    pub root: PathBuf,
    git_dir: PathBuf,
}

/// What an attempt changed, compared with where it started.
pub struct Change {
    pub patch: Vec<u8>,
    pub paths: Vec<String>,
    /// Symlinks and submodules, which could point a later step outside the checkout.
    pub links: Vec<String>,
}

fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR"] {
        command.env_remove(name);
    }
    // Hooks and commit signing belong to the user's own commits.
    command.args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", "-c", "core.quotePath=false"]);
    command
}

fn output(command: &mut Command) -> Result<Vec<u8>> {
    let result = command.output().context("Couldn't run git")?;
    if !result.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&result.stderr).trim());
    }
    Ok(result.stdout)
}

fn text(command: &mut Command) -> Result<String> {
    Ok(String::from_utf8(output(command)?).context("git returned text that isn't UTF-8")?.trim().to_string())
}

fn split_nul(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8(part.to_vec()).context("A file name isn't valid UTF-8"))
        .collect()
}

impl Repo {
    pub fn find(dir: &Path) -> Result<Self> {
        let root =
            text(command(dir).args(["rev-parse", "--show-toplevel"])).context("Run this inside a Git repository")?;
        let git_dir = text(command(dir).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
        Ok(Self { root: root.into(), git_dir: git_dir.into() })
    }

    pub fn head(&self) -> Result<String> {
        text(command(&self.root).args(["rev-parse", "--verify", "HEAD^{commit}"]))
            .context("Make a first commit before running this")
    }

    pub fn has_uncommitted_changes(&self) -> Result<bool> {
        Ok(!output(command(&self.root).args(["status", "--porcelain", "--untracked-files=no"]))?.is_empty())
    }

    pub fn tracked_files(&self, commit: &str) -> Result<Vec<String>> {
        split_nul(&output(command(&self.root).args(["ls-tree", "-r", "-z", "--name-only", commit]))?)
    }

    /// The ID of what each file and folder holds at `commit`.
    pub fn objects(&self, commit: &str) -> Result<HashMap<String, String>> {
        let listed = split_nul(&output(command(&self.root).args(["ls-tree", "-r", "-t", "-z", commit]))?)?;
        let entry = |line: &String| {
            let (meta, path) = line.split_once('\t')?;
            Some((path.to_string(), meta.split(' ').nth(2)?.to_string()))
        };
        Ok(listed.iter().filter_map(entry).collect())
    }

    /// A separate copy at `commit`. It shares stored objects but not branches or settings,
    /// so nothing done inside it can move the user's refs.
    pub fn checkout(&self, commit: &str, to: &Path) -> Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        output(
            command(&self.root)
                .args(["clone", "--quiet", "--shared", "--no-checkout", "--no-tags", "--"])
                .arg(&self.git_dir)
                .arg(to),
        )?;
        output(command(to).args(["checkout", "--quiet", "--detach", commit]))?;
        output(command(to).args(["remote", "remove", "origin"]))?;
        Ok(())
    }

    /// Run git against a workspace using this repository's settings and a private index.
    /// The workspace's own `.git` was in reach of an agent, so it isn't trusted.
    fn outside(&self, workspace: &Path, index: &Path) -> Command {
        let mut command = command(workspace);
        command.env("GIT_DIR", &self.git_dir).env("GIT_WORK_TREE", workspace).env("GIT_INDEX_FILE", index).args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.bare=false",
        ]);
        command
    }

    /// The tree a workspace holds now, tracked and new files alike. Ignored files are left out.
    pub fn snapshot(&self, workspace: &Path, commit: &str, index: &Path) -> Result<String> {
        output(self.outside(workspace, index).args(["read-tree", commit]))?;
        output(self.outside(workspace, index).args(["add", "--all", "--", "."]))?;
        text(self.outside(workspace, index).args(["write-tree"]))
    }

    /// `commit` with only these paths taken from the workspace.
    pub fn snapshot_of(&self, workspace: &Path, commit: &str, index: &Path, paths: &[String]) -> Result<String> {
        output(self.outside(workspace, index).args(["read-tree", commit]))?;
        output(
            self.outside(workspace, index)
                .env("GIT_LITERAL_PATHSPECS", "1")
                .args(["add", "--all", "--force", "--"])
                .args(paths),
        )?;
        text(self.outside(workspace, index).args(["write-tree"]))
    }

    pub fn change(&self, before: &str, after: &str) -> Result<Change> {
        let diff = ["diff-tree", "-r", "--no-renames", "--no-ext-diff", "--no-textconv"];
        let patch = output(command(&self.root).args(diff).args(["-p", "--binary", "--full-index", before, after]))?;
        let raw = split_nul(&output(command(&self.root).args(diff).args(["-z", "--raw", before, after]))?)?;
        let (mut paths, mut links) = (Vec::new(), Vec::new());
        for pair in raw.chunks(2) {
            let [meta, path] = pair else { bail!("git returned an unexpected change list") };
            let new_mode = meta.split(' ').nth(1).unwrap_or_default();
            if new_mode == "120000" || new_mode == "160000" {
                links.push(path.clone());
            }
            paths.push(path.clone());
        }
        Ok(Change { patch, paths, links })
    }

    /// `onto` with a patch applied, or None if it conflicts. Works on stored objects alone, so nothing that ran in a
    /// checkout can affect the result.
    pub fn with_patch(&self, onto: &str, patch: &Path, index: &Path) -> Result<Option<String>> {
        let private = || {
            let mut command = command(&self.root);
            command.env("GIT_INDEX_FILE", index);
            command
        };
        output(private().args(["read-tree", onto]))?;
        if std::fs::metadata(patch)?.len() == 0 {
            return Ok(Some(text(private().arg("write-tree"))?));
        }
        let applied = private().args(["apply", "--cached", "--3way", "--binary", "--"]).arg(patch).output()?;
        if applied.status.success() { Ok(Some(text(private().arg("write-tree"))?)) } else { Ok(None) }
    }

    /// Saves a tree as a commit. It isn't on any branch.
    pub fn save(&self, tree: &str, parent: &str, message: &str) -> Result<String> {
        let mut command = command(&self.root);
        let has_name =
            Command::new("git").current_dir(&self.root).args(["config", "user.email"]).output()?.status.success();
        if !has_name {
            for who in ["AUTHOR", "COMMITTER"] {
                command
                    .env(format!("GIT_{who}_NAME"), "tiermatic")
                    .env(format!("GIT_{who}_EMAIL"), "tiermatic@localhost");
            }
        }
        text(command.args(["commit-tree", tree, "-p", parent, "-m", message]))
    }

    /// Keeps a run's work from being tidied away by Git before it's on a branch.
    /// The name can't start `refs/tiermatic/`, or Git would read `tiermatic/1` as this and not as the branch.
    pub fn hold(&self, run: i64, commit: &str) -> Result<()> {
        output(command(&self.root).args(["update-ref", &format!("refs/tiermatic-runs/{run}"), commit]))?;
        Ok(())
    }

    /// Create a branch. Fails if there is one with that name already.
    pub fn publish(&self, commit: &str, branch: &str) -> Result<()> {
        output(command(&self.root).args(["update-ref", &format!("refs/heads/{branch}"), commit, ""]))?;
        Ok(())
    }

    /// The ID of what a path holds in a commit or tree.
    pub fn object(&self, tree: &str, path: &str) -> Result<Option<String>> {
        let found =
            command(&self.root).args(["rev-parse", "--verify", "--quiet", &format!("{tree}:{path}")]).output()?;
        Ok(found.status.success().then(|| String::from_utf8_lossy(&found.stdout).trim().to_string()))
    }

    /// Whether everything on a branch is in `into`, by a merge, a squash or a rebase.
    pub fn is_merged(&self, branch: &str, into: &str) -> Result<bool> {
        let branch = format!("refs/heads/{branch}");
        if self.is_ancestor(&branch, into)? {
            return Ok(true);
        }
        let run = |args: &[&str]| -> Result<Option<String>> {
            let output = command(&self.root).args(args).output()?;
            Ok(output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
        };
        // Merging it now would change nothing.
        let tree = text(command(&self.root).args(["rev-parse", &format!("{into}^{{tree}}")]))?;
        if run(&["merge-tree", "--write-tree", into, &branch])?.is_some_and(|merged| merged == tree) {
            return Ok(true);
        }
        // The same changes are there as one commit, or commit by commit, and other work has since gone on top.
        let Some(start) = run(&["merge-base", into, &branch])? else { return Ok(false) };
        let squashed = self.save(&format!("{branch}^{{tree}}"), &start, "squashed")?;
        let there = |commit: &str| -> Result<bool> {
            let missing = run(&["cherry", into, commit])?.unwrap_or_default();
            Ok(!missing.is_empty() && missing.lines().all(|line| line.starts_with('-')))
        };
        Ok(there(&squashed)? || there(&branch)?)
    }

    /// The branch that's checked out, if there is one.
    pub fn current_branch(&self) -> Result<Option<String>> {
        let output = command(&self.root).args(["symbolic-ref", "--quiet", "--short", "HEAD"]).output()?;
        Ok(output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
    }

    pub fn is_ancestor(&self, commit: &str, of: &str) -> Result<bool> {
        Ok(command(&self.root).args(["merge-base", "--is-ancestor", commit, of]).output()?.status.success())
    }

    pub fn has_branch(&self, branch: &str) -> Result<bool> {
        let name = format!("refs/heads/{branch}");
        Ok(command(&self.root).args(["show-ref", "--verify", "--quiet", &name]).status()?.success())
    }

    /// Items with a commit on a branch made by `merge`.
    pub fn merged_items(&self, base: &str, branch: &str) -> Result<HashSet<String>> {
        let format = format!("--format=%(trailers:key={TASK_TRAILER},valueonly)");
        let log = text(command(&self.root).args(["log", &format, &format!("{base}..refs/heads/{branch}"), "--"]))?;
        Ok(log.lines().map(str::trim).filter(|line| !line.is_empty()).map(String::from).collect())
    }

    /// Whether `commit` is already on the remote's branch, as of the last fetch.
    pub fn is_on_remote(&self, commit: &str, remote: &str, branch: &str) -> Result<bool> {
        let name = format!("refs/remotes/{remote}/{branch}");
        Ok(command(&self.root).args(["merge-base", "--is-ancestor", commit, &name]).output()?.status.success())
    }

    /// Never forces. The user's own push hooks run, because this leaves their machine.
    pub fn push(&self, remote: &str, branch: &str) -> Result<()> {
        let refs = format!("refs/heads/{branch}:refs/heads/{branch}");
        let result =
            Command::new("git").current_dir(&self.root).args(["push", "--quiet", "--", remote, &refs]).output()?;
        ensure!(result.status.success(), "Couldn't push {branch}: {}", String::from_utf8_lossy(&result.stderr).trim());
        Ok(())
    }

    pub fn check_new_branch(&self, branch: &str) -> Result<()> {
        output(command(&self.root).args(["check-ref-format", "--branch", branch]))
            .with_context(|| format!("`{branch}` isn't a valid branch name"))?;
        ensure!(
            !self.has_branch(branch)?,
            "The branch `{branch}` already exists. Delete it or pass --branch with another name."
        );
        Ok(())
    }
}

/// Apply a patch in one of our own checkouts. Returns false when it doesn't fit.
pub fn apply(checkout: &Path, patch: &Path) -> Result<bool> {
    let result = command(checkout).args(["apply", "--index", "--3way", "--binary", "--"]).arg(patch).output()?;
    Ok(result.status.success())
}

/// Move one of our own checkouts to another commit, dropping any changes to tracked files.
pub fn switch(checkout: &Path, commit: &str) -> Result<()> {
    output(command(checkout).args(["checkout", "--quiet", "--force", "--detach", commit]))?;
    Ok(())
}
