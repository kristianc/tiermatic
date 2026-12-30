//! The merge queue. Accepted work goes onto its job's line one change at a time, checked again whenever the line has
//! moved since the work was started. Also makes the branch at the end.

use crate::check::{self, Verdict};
use crate::config::Config;
use crate::fingerprint;
use crate::git::{self, Repo, TASK_TRAILER};
use crate::item;
use crate::store::{Run, Stage, Store, Task};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// A checkout that follows the line, so that setup runs once and not for every change.
pub struct Line<'a> {
    repo: &'a Repo,
    checkout: PathBuf,
    log: PathBuf,
    /// The setups that have been run in it.
    ready: Vec<Vec<String>>,
    pub commit: String,
}

pub enum Landing {
    On(String),
    Refused(String),
    Cancelled,
}

/// An accepted attempt that isn't in the run yet.
pub struct Work<'a> {
    pub task: &'a Task,
    pub attempt: i64,
    pub worker: &'a str,
    /// The commit it was made from and checked against.
    pub base: &'a str,
}

impl<'a> Line<'a> {
    pub fn new(repo: &'a Repo, workspaces: &Path, log: PathBuf, commit: &str) -> Result<Self> {
        let checkout = workspaces.join("line");
        if checkout.exists() {
            std::fs::remove_dir_all(&checkout)?;
        }
        std::fs::create_dir_all(workspaces)?;
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(Self { repo, checkout, log, ready: Vec::new(), commit: commit.into() })
    }

    /// Puts a commit in the checkout, with the job's setup done.
    fn show(&mut self, commit: &str, config: &Config, cancel: &AtomicBool) -> Result<Verdict> {
        if self.checkout.exists() {
            git::switch(&self.checkout, commit)?;
        } else {
            self.repo.checkout(commit, &self.checkout)?;
        }
        if self.ready.contains(&config.setup) {
            return Ok(Verdict::Passed);
        }
        let setup: Vec<_> = config.setup.iter().map(String::as_str).collect();
        match check::commands(config, &setup, "", &self.checkout, &self.log, cancel)? {
            Verdict::Failed(why) => bail!("Setup failed: {why}"),
            Verdict::Passed => self.ready.push(config.setup.clone()),
            Verdict::Cancelled => return Ok(Verdict::Cancelled),
        }
        Ok(Verdict::Passed)
    }

    /// Adds one accepted change, or says why it no longer fits.
    pub fn land(
        &mut self,
        store: &Store,
        run: &Run,
        stage: &Stage,
        work: &Work,
        cancel: &AtomicBool,
    ) -> Result<Landing> {
        let (config, item) = (&stage.job.config, &work.task.item);
        let patch = store.attempt_dir(run.id, work.attempt).join("change.patch");
        let index = self.checkout.with_extension("index");
        let from = self.commit.clone();
        let Some(tree) = self.repo.with_patch(&from, &patch, &index)? else {
            let why = "The change passes its checks, but conflicts with work accepted since it was started. \
                       You now have that work in your copy, so make the change again on top of it.";
            return Ok(Landing::Refused(why.into()));
        };
        let commit = self.repo.save(&tree, &from, &message(run, stage, work))?;

        if from != work.base {
            let alone =
                self.repo.with_patch(work.base, &patch, &index)?.context("An accepted change no longer applies")?;
            let change = self.repo.change(&from, &tree)?;
            // What the bugs proved still holds if the change and the files it tests are the same as they were then.
            let tested = config.accept.iter().filter_map(|rule| rule.catches_bugs.as_ref());
            let tested = tested.map(|bugs| item::text(&bugs.file, item));
            let mut same = true;
            for path in change.paths.iter().cloned().chain(tested) {
                same = same && self.repo.object(&alone, &path)? == self.repo.object(&tree, &path)?;
            }
            let mut verdict = check::paths(config, item, &change)?;
            if verdict == Verdict::Passed {
                verdict = self.show(&commit, config, cancel)?;
            }
            if verdict == Verdict::Passed {
                verdict = check::rules(config, item, &self.checkout, &self.log, !same, cancel)?;
            }
            match verdict {
                Verdict::Passed => {}
                Verdict::Cancelled => return Ok(Landing::Cancelled),
                Verdict::Failed(why) => {
                    return Ok(Landing::Refused(format!(
                        "It passes alone, but not with the work accepted since:\n\n{why}"
                    )));
                }
            }
        }

        self.repo.hold(run.id, &commit)?;
        crate::crash_point("held");
        let mut settled = Vec::new();
        for at in [run.base.as_str(), &from, &commit] {
            settled.push(fingerprint::of(config, item, &work.task.prompt, self.repo.object(at, item)?.as_deref())?);
        }
        store.land(work.task, work.attempt, work.worker, &commit, &settled)?;
        crate::crash_point("landed");
        self.commit = commit.clone();
        Ok(Landing::On(commit))
    }

    /// Runs the `final` checks of these jobs. Returns the first that fails: its job, and why.
    pub fn finals(&mut self, stages: &[Stage], cancel: &AtomicBool) -> Result<Finals> {
        let mut seen = Vec::new();
        for stage in stages {
            let config = &stage.job.config;
            for command in &config.final_checks {
                if seen.contains(&command) {
                    continue;
                }
                seen.push(command);
                let commit = self.commit.clone();
                let mut verdict = self.show(&commit, config, cancel)?;
                if verdict == Verdict::Passed {
                    verdict = check::commands(config, &[command], "", &self.checkout, &self.log, cancel)?;
                }
                match verdict {
                    Verdict::Passed => {}
                    Verdict::Cancelled => return Ok(Finals::Cancelled),
                    Verdict::Failed(why) => return Ok(Finals::Failed { job: stage.job.name.clone(), why }),
                }
            }
        }
        Ok(Finals::Passed)
    }
}

pub enum Finals {
    Passed,
    Cancelled,
    Failed { job: String, why: String },
}

fn message(run: &Run, stage: &Stage, work: &Work) -> String {
    let config = &stage.job.config;
    let model = config.workers.get(work.worker).and_then(|w| w.model.clone()).unwrap_or_default();
    let subject = item::text(config.commit.as_deref().unwrap_or("{item}"), &work.task.item);
    let mut text = format!("{}\n\n{TASK_TRAILER}: {}\n", subject.trim(), work.task.item);
    if run.project.is_ordered() {
        text += &format!("Tiermatic-Job: {}\n", stage.job.name);
    }
    text += &format!("Tiermatic-Worker: {} {model}", work.worker);
    text.trim().into()
}

pub struct Merged {
    pub included: usize,
    pub left_out: Vec<(String, String)>,
}

/// Makes a branch from everything the run has accepted, once it passes the `final` checks.
pub fn merge(
    repo: &Repo,
    store: &Store,
    run: &Run,
    workspaces: &Path,
    branch: &str,
    cancel: &AtomicBool,
) -> Result<Merged> {
    repo.check_new_branch(branch)?;
    let log = store.dir.join("runs").join(run.id.to_string()).join("merge.log");
    let stages = store.stages(run.id)?;
    let tasks = store.tasks(run.id)?;

    // The last job that got anywhere. If its `final` checks failed, that's the commit it started from.
    let mut line = Line::new(repo, workspaces, log.clone(), &run.base)?;
    let mut left_out = Vec::new();
    let mut reached = 0;
    for (at, stage) in stages.iter().enumerate() {
        let Some(commit) = (if stage.status == "broken" { &stage.input } else { &stage.line }) else { break };
        line.commit = commit.clone();
        reached = at + 1;
        // Runs from before there was a merge queue have accepted work that was never put together.
        for task in tasks.iter().filter(|t| t.stage == stage.id && t.state == "accepted" && t.commit.is_none()) {
            let (attempt, worker) = store.accepted_attempt(task)?;
            match line.land(store, run, stage, &Work { task, attempt, worker: &worker, base: &run.base }, cancel)? {
                Landing::On(_) => {}
                Landing::Refused(why) => left_out.push((task.item.clone(), first_line(&why))),
                Landing::Cancelled => bail!("Stopped. No branch was created."),
            }
        }
    }
    if line.commit == run.base {
        ensure!(left_out.is_empty(), "None of the accepted work could be combined. See {}", log.display());
        bail!("Run {} has no accepted work to merge.", run.id);
    }

    let mut included = 0;
    for stage in &stages {
        let landed: Vec<_> =
            store.tasks(run.id)?.into_iter().filter(|t| t.stage == stage.id && t.commit.is_some()).collect();
        if stage.status == "broken" || landed.is_empty() {
            continue;
        }
        if !stage.job.name.is_empty() {
            println!("{}", stage.job.name);
        }
        for task in &landed {
            println!("✓ {}", task.item);
        }
        included += landed.len();
    }

    // A job that finished has passed its own. One that stopped halfway hasn't been through them.
    let halfway = stages[..reached].last().is_some_and(|stage| stage.status == "working");
    if halfway {
        match line.finals(&stages[..reached], cancel)? {
            Finals::Passed => {}
            Finals::Cancelled => bail!("Stopped. No branch was created."),
            Finals::Failed { job, why } => {
                bail!("The combined work fails a `final` check from the job `{job}`, so no branch was created.\n{why}")
            }
        }
    }
    let commit = line.commit.clone();
    if !run.project.final_checks.is_empty() {
        let mut verdict = Verdict::Passed;
        for stage in &stages[..reached] {
            if verdict == Verdict::Passed {
                verdict = line.show(&commit, &stage.job.config, cancel)?;
            }
        }
        let checks: Vec<_> = run.project.final_checks.iter().map(String::as_str).collect();
        if verdict == Verdict::Passed {
            verdict = check::commands(&stages[0].job.config, &checks, "", &line.checkout, &log, cancel)?;
        }
        match verdict {
            Verdict::Passed => {}
            Verdict::Failed(why) => bail!("The combined work fails a `final` check, so no branch was created.\n{why}"),
            Verdict::Cancelled => bail!("Stopped. No branch was created."),
        }
    }
    repo.publish(&commit, branch)?;
    store.set_branch(run.id, branch)?;

    // Once this is merged, items will hold what they hold here. That isn't new work.
    let mut settled = Vec::new();
    for task in store.tasks(run.id)?.iter().filter(|t| t.commit.is_some()) {
        if let Some(stage) = stages.iter().find(|stage| stage.id == task.stage && stage.status != "broken") {
            let contents = repo.object(&commit, &task.item)?;
            settled.push(fingerprint::of(&stage.job.config, &task.item, &task.prompt, contents.as_deref())?);
        }
    }
    store.settle(&settled, "accepted")?;
    Ok(Merged { included, left_out })
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim_end_matches(':').into()
}
