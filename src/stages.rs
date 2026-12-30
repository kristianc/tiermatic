//! Takes a run through its jobs. Each starts from the commit the last one saved.

use crate::git::Repo;
use crate::merge::{Finals, Line};
use crate::plan::{self, Piece};
use crate::project::Job;
use crate::scheduler::Scheduler;
use crate::store::{Run, Stage, Store};
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::atomic::AtomicBool;

pub struct Journey<'a> {
    pub repo: &'a Repo,
    pub store: &'a Store,
    pub run: &'a Run,
    pub workspaces: &'a Path,
    pub cancel: &'a AtomicBool,
    pub keep: bool,
}

/// Decides which of a job's tasks to start, given the commit it starts from. None means it was told to stop.
pub type Choose<'a> = &'a dyn Fn(&Job, &str) -> Result<Option<Vec<Piece>>>;

const STOPPED: &str = "you stopped it";

impl Journey<'_> {
    /// Returns why it stopped early, if it did.
    pub fn work(&self, choose: Choose) -> Result<Option<String>> {
        let mut input = self.run.base.clone();
        let count = self.store.stages(self.run.id)?.len();
        for at in 0..count {
            let mut stage = self.store.stages(self.run.id)?.swap_remove(at);
            if stage.status == "waiting" {
                if !stage.job.name.is_empty() {
                    println!("\n== {}", stage.job.name);
                }
                let Some(pieces) = choose(&stage.job, &input)? else { return Ok(Some(STOPPED.into())) };
                self.store.open_stage(stage.id, &input, &pieces)?;
                crate::crash_point("opened");
                stage = self.store.stages(self.run.id)?.swap_remove(at);
            } else if stage.status == "working" {
                if !stage.job.name.is_empty() {
                    println!("\n== {}", stage.job.name);
                }
                if stage.input.is_none() {
                    self.store.start_stage(stage.id, &input)?;
                    (stage.input, stage.line) = (Some(input.clone()), Some(input.clone()));
                }
            }
            if stage.status != "done"
                && let Some(why) = self.one(at, &stage)?
            {
                return Ok(Some(why));
            }
            input = self.store.stages(self.run.id)?.swap_remove(at).line.context("A finished job has no commit")?;
        }
        Ok(None)
    }

    fn one(&self, at: usize, stage: &Stage) -> Result<Option<String>> {
        let name = &stage.job.name;
        let tasks: Vec<_> = self.store.tasks(self.run.id)?.into_iter().filter(|t| t.stage == stage.id).collect();
        let to_do = tasks.iter().filter(|t| !settled(&t.state)).count();
        if name.is_empty() {
            println!("Run {} · tasks to do: {to_do}", self.run.id);
        } else if to_do == 0 && tasks.is_empty() {
            if !self.run.by_wake {
                println!("Nothing to do");
            }
        } else {
            println!("Tasks to do: {to_do}");
        }
        let (input, start) = (stage.input.as_deref().unwrap_or(&self.run.base), stage.line.as_deref());
        let log = self.store.dir.join("runs").join(self.run.id.to_string()).join("line.log");
        let line = Line::new(self.repo, self.workspaces, log, start.unwrap_or(input))?;
        let (stopped, mut line) =
            Scheduler::new(self.repo, self.store, self.run, stage, line, self.workspaces, self.cancel, self.keep)?
                .work()?;
        if stopped.is_some() {
            return Ok(stopped);
        }

        let count = |state: &str| -> Result<usize> {
            Ok(self.store.tasks(self.run.id)?.iter().filter(|t| t.stage == stage.id && t.state == state).count())
        };
        let (failed, deferred) = (count("failed")?, count("deferred")?);
        if deferred > 0 {
            println!("{name} reached its budget, so {deferred} of its tasks are left for another time");
        }
        if stage.job.required && failed + deferred > 0 {
            return Ok(Some(format!("{name} is required, and {} of its tasks didn't get done", failed + deferred)));
        }
        if line.commit != input && !name.is_empty() {
            let stages = self.store.stages(self.run.id)?;
            match line.finals(&stages[..=at], self.cancel)? {
                Finals::Passed => self.store.set_failed_branch(self.run.id, None)?,
                Finals::Cancelled => return Ok(Some(STOPPED.into())),
                Finals::Failed { job, why } => return self.broken(stage, &line.commit, &job, &why).map(Some),
            }
        }
        crate::crash_point("finals");
        self.store.set_stage_status(stage.id, "done")?;
        Ok(None)
    }

    /// Keeps the work where a person can look at it, and leaves the run at the last commit that was good.
    fn broken(&self, stage: &Stage, commit: &str, job: &str, why: &str) -> Result<String> {
        let branch = format!("tiermatic/{}-failed", self.run.id);
        if !self.repo.has_branch(&branch)? {
            self.repo.publish(commit, &branch)?;
        }
        self.store.set_failed_branch(self.run.id, Some(&branch))?;
        self.store.set_stage_status(stage.id, "broken")?;
        let whose = if job == stage.job.name { String::new() } else { format!(", which comes from the job {job},") };
        eprintln!("\nAfter {}, a `final` check{whose} fails:\n{why}\n\nThe work is on {branch}.", stage.job.name);
        Ok(format!("a `final` check from {job} fails after {}", stage.job.name))
    }
}

/// Whether there's nothing more to do for a task unless a person asks.
fn settled(state: &str) -> bool {
    matches!(state, "accepted" | "skipped" | "failed" | "deferred")
}

/// The last commit that everything up to it was good at.
pub fn tip(run: &Run, stages: &[Stage]) -> String {
    let good = |stage: &Stage| if stage.status == "broken" { stage.input.clone() } else { stage.line.clone() };
    stages.iter().map_while(good).last().unwrap_or_else(|| run.base.clone())
}

/// Everything the job lists at that commit.
pub fn all(repo: &Repo, job: &Job, commit: &str) -> Result<Option<Vec<Piece>>> {
    plan::pieces(&job.config, &repo.tracked_files(commit)?).map(Some)
}
