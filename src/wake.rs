//! `tiermatic wake`: check whether there's anything to do, do it, and sleep until next time.

use crate::check::{self, Verdict};
use crate::clock::{self, TimeOfDay};
use crate::config::Config;
use crate::fingerprint;
use crate::git::Repo;
use crate::plan::{self, Piece};
use crate::process::{self, Outcome};
use crate::project::{Job, Project};
use crate::stages::{self, Choose};
use crate::store::{Run, Store};
use anyhow::{Context, Result, bail, ensure};
use std::cell::RefCell;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub enum When {
    /// Check once, now. For cron and other schedulers.
    Now,
    At(Vec<TimeOfDay>),
    Every(Duration),
}

/// Returns whether everything it found to do got done.
pub fn wake(repo: &Repo, store: &Store, file: &Path, when: &When) -> Result<bool> {
    // Find mistakes now, while someone is watching.
    let project = load(file)?;
    let cancel = crate::cancel_on_signals()?;
    if matches!(when, When::Now) {
        return check(repo, store, file, &cancel);
    }

    let _lock = crate::try_lock(store, "wake.lock")?
        .context("Tiermatic is already set to wake here. Stop it with `tiermatic down`.")?;
    crate::write_pid(&store.dir.join("wake.pid"))?;
    let most = project.budget.map_or(0.0, |budget| budget.total);
    println!("Each time it wakes it can spend up to ${most:.2}. Stop it with Ctrl-C or `tiermatic down`.");
    let mut next = match when {
        When::At(times) => clock::next(times, clock::now())?,
        _ => clock::now(),
    };
    loop {
        if next > clock::now() {
            let until = clock::text(next)?;
            std::fs::write(store.dir.join("wake.next"), format!("Asleep until {until}"))?;
            println!("Asleep until {until}");
        }
        // Compares clock times rather than counting down, because a countdown stops while the computer is asleep.
        while clock::now() < next && !cancel.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(500));
        }
        if cancel.load(Ordering::SeqCst) {
            return Ok(true);
        }
        println!("\nAwake at {}", clock::text(clock::now())?);
        std::fs::write(store.dir.join("wake.next"), "Awake")?;
        // One bad night, such as a mistake in the file, shouldn't stop the next.
        if let Err(error) = check(repo, store, file, &cancel) {
            eprintln!("Error: {error:#}");
        }
        next = match when {
            When::At(times) => clock::next(times, clock::now())?,
            When::Every(gap) => clock::now() + gap.as_secs() as i64,
            When::Now => unreachable!("handled above"),
        };
    }
}

fn load(file: &Path) -> Result<Project> {
    let project = Project::load(file)?;
    ensure!(project.budget.is_some(), "Add a `budget` first. `wake` spends money when nobody is watching.");
    crate::check_programs(&project)?;
    Ok(project)
}

fn check(repo: &Repo, store: &Store, file: &Path, cancel: &AtomicBool) -> Result<bool> {
    let Some(_lock) = crate::try_lock(store, "lock")? else {
        println!("Another run is still going, so there's nothing to start.");
        return Ok(true);
    };
    crate::write_pid(&store.dir.join("pid"))?;
    let project = load(file)?;
    let base = repo.head()?;
    let _awake = StayAwake::start();

    // Finish what an earlier wake-up couldn't, such as when the computer was switched off halfway through.
    let runs = store.runs()?;
    let last = runs.last().map(|run| run.id);
    for run in runs.into_iter().filter(|run| run.by_wake && run.branch.is_none() && run.failed_branch.is_none()) {
        if Some(run.id) == last && matches!(run.status.as_str(), "running" | "stopped: you stopped it") {
            println!("Carrying on with run {}, which was interrupted", run.id);
            store.reopen(&run)?;
            return finish(repo, store, &run, cancel, &|job, commit| to_do(repo, store, job, commit, "", cancel));
        }
        if publish(repo, store, &run, cancel)? {
            return Ok(true);
        }
    }
    if let Some(branch) = unmerged(repo, store, &base)? {
        println!(
            "Waiting for {branch} to be merged or deleted before doing any more. If it was merged on GitHub, pull first."
        );
        return Ok(true);
    }

    learn_from_old_runs(repo, store)?;
    for (at, job) in project.jobs.iter().enumerate() {
        let Some(pieces) = to_do(repo, store, job, &base, &job.name, cancel)? else { return Ok(false) };
        if pieces.is_empty() {
            continue;
        }
        let run = store.create_run(&base, &project, true)?;
        for stage in &store.stages(run.id)?[..at] {
            store.open_stage(stage.id, &base, &[])?;
            store.set_stage_status(stage.id, "done")?;
        }
        let found = RefCell::new(Some(pieces));
        return finish(repo, store, &run, cancel, &|job, commit| match found.take() {
            Some(pieces) => Ok(Some(pieces)),
            None => to_do(repo, store, job, commit, "", cancel),
        });
    }
    Ok(true)
}

/// Does the work and puts what was accepted on a branch, even if something went wrong on the way.
fn finish(repo: &Repo, store: &Store, run: &Run, cancel: &AtomicBool, choose: Choose) -> Result<bool> {
    let result = crate::work(repo, store, run, cancel, false, choose);
    if !cancel.load(Ordering::SeqCst) {
        println!();
        publish(repo, store, &store.run(Some(run.id))?, cancel)?;
    }
    Ok(result? == 0 && store.run(Some(run.id))?.failed_branch.is_none())
}

/// Returns whether there's now a branch to wait for.
fn publish(repo: &Repo, store: &Store, run: &Run, cancel: &AtomicBool) -> Result<bool> {
    let tip = stages::tip(run, &store.stages(run.id)?);
    if tip == run.base {
        return Ok(run.failed_branch.is_some());
    }
    // The first name is taken if someone carried on with a run that already had a branch.
    let mut branch = format!("tiermatic/{}", run.id);
    let mut number = 2;
    while repo.has_branch(&branch)? {
        branch = format!("tiermatic/{}-{number}", run.id);
        number += 1;
    }
    if let Err(error) = crate::combine(repo, store, run, &branch, cancel) {
        if cancel.load(Ordering::SeqCst) {
            return Err(error);
        }
        // Without a branch there would be nothing to merge, delete or look at.
        eprintln!("{error:#}");
        let branch = format!("tiermatic/{}-failed", run.id);
        if !repo.has_branch(&branch)? {
            repo.publish(&tip, &branch)?;
        }
        store.set_failed_branch(run.id, Some(&branch))?;
        println!("The work is on {branch}.");
    }
    Ok(true)
}

/// A branch from an earlier run that's still there and isn't in `base`.
fn unmerged(repo: &Repo, store: &Store, base: &str) -> Result<Option<String>> {
    let current = repo.current_branch()?;
    for run in store.runs()?.into_iter().filter(|run| !run.merged) {
        let mut any = false;
        for branch in [&run.branch, &run.failed_branch].into_iter().flatten() {
            if repo.has_branch(branch)? {
                // Having the branch itself checked out isn't the same as having merged it.
                if current.as_ref() == Some(branch) || !repo.is_merged(branch, base)? {
                    return Ok(Some(branch.clone()));
                }
                any = true;
            }
        }
        if any {
            store.set_merged(run.id)?;
        }
    }
    Ok(None)
}

/// The job's tasks that are worth starting, or None if it was stopped while looking.
fn to_do(
    repo: &Repo,
    store: &Store,
    job: &Job,
    base: &str,
    label: &str,
    cancel: &AtomicBool,
) -> Result<Option<Vec<Piece>>> {
    let config = &job.config;
    let all = plan::pieces(config, &repo.tracked_files(base)?)?;
    let (mut accepted, mut failed, mut no_need) = (0, 0, 0);
    let (contents, settled) = (repo.objects(base)?, store.settled()?);
    let mut pieces = Vec::new();
    for piece in all {
        let print = fingerprint::of(config, &piece.item, &piece.prompt, contents.get(&piece.item).map(String::as_str))?;
        match settled.get(&print).map(String::as_str) {
            Some("accepted") => accepted += 1,
            Some("failed") => failed += 1,
            Some(_) => no_need += 1,
            None => pieces.push(piece),
        }
    }

    if let Some(skip_if) = config.tasks.skip_if.as_ref().filter(|_| !pieces.is_empty()) {
        let workspace = crate::workspaces(repo)?.join("wake");
        if workspace.exists() {
            std::fs::remove_dir_all(&workspace)?;
        }
        let needed = needed(repo, store, config, skip_if, base, &pieces, &workspace, cancel);
        let _ = std::fs::remove_dir_all(&workspace);
        let Some(needed) = needed? else { return Ok(None) };
        no_need += pieces.len() - needed.len();
        pieces = needed;
    }

    let found = if pieces.is_empty() { "Nothing to do".into() } else { format!("Found work: {}", pieces.len()) };
    let rest =
        [(no_need, "needing none"), (accepted, "already accepted"), (failed, "failed before and unchanged since")];
    let rest: Vec<_> =
        rest.iter().filter(|(count, _)| *count > 0).map(|(count, why)| format!("{count} {why}")).collect();
    let label = if label.is_empty() { String::new() } else { format!("{label}: ") };
    println!("{label}{found}{}", if rest.is_empty() { String::new() } else { format!(" ({})", rest.join(", ")) });
    Ok(Some(pieces))
}

/// Runs from before there were fingerprints settled work too. This happens once.
fn learn_from_old_runs(repo: &Repo, store: &Store) -> Result<()> {
    const DONE: &str = "old runs";
    if store.settled()?.contains_key(DONE) {
        return Ok(());
    }
    for run in store.runs()? {
        let stages = store.stages(run.id)?;
        let tasks = store.tasks(run.id)?;
        // The commit may be gone, after a rebase for example.
        let Ok(contents) = repo.objects(&run.base) else { continue };
        for outcome in ["accepted", "failed"] {
            let mut prints = Vec::new();
            for task in tasks.iter().filter(|t| t.state == outcome && t.commit.is_none()) {
                if let Some(stage) = stages.iter().find(|stage| stage.id == task.stage) {
                    let held = contents.get(&task.item).map(String::as_str);
                    prints.push(fingerprint::of(&stage.job.config, &task.item, &task.prompt, held)?);
                }
            }
            store.settle(&prints, outcome)?;
        }
    }
    store.settle(&[DONE.into()], "skipped")
}

/// Uses one checkout for all of them, so looking doesn't mean installing everything once per task.
#[allow(clippy::too_many_arguments)]
fn needed(
    repo: &Repo,
    store: &Store,
    config: &Config,
    skip_if: &str,
    base: &str,
    pieces: &[Piece],
    workspace: &Path,
    cancel: &AtomicBool,
) -> Result<Option<Vec<Piece>>> {
    let log = store.dir.join("wake.log");
    std::fs::write(&log, "")?;
    repo.checkout(base, workspace)?;
    let setup: Vec<_> = config.setup.iter().map(String::as_str).collect();
    match check::commands(config, &setup, "", workspace, &log, cancel)? {
        Verdict::Passed => {}
        Verdict::Cancelled => return Ok(None),
        Verdict::Failed(why) => bail!("Setup failed: {why}"),
    }
    let mut needed = Vec::new();
    for piece in pieces {
        match check::shell(config, skip_if, &piece.item, &[], workspace, &log, config.check_timeout()?, cancel)? {
            Outcome::Exited(0) => {}
            Outcome::Cancelled => return Ok(None),
            Outcome::Exited(126 | 127) => bail!("`{skip_if}` can't run: {}", process::tail(&log, 300)),
            _ => needed.push(piece.clone()),
        }
    }
    Ok(Some(needed))
}

/// Stops a Mac dozing off halfway through a run. It can't wake one that's already asleep.
struct StayAwake(Option<Child>);

impl StayAwake {
    fn start() -> Self {
        let start = || {
            let pid = std::process::id().to_string();
            Command::new("/usr/bin/caffeinate").args(["-i", "-w", &pid]).stdin(Stdio::null()).spawn().ok()
        };
        Self(if cfg!(target_os = "macos") { start() } else { None })
    }
}

impl Drop for StayAwake {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
