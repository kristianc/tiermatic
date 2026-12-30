//! A whole `tiermatic.yml`: one job, or a list of jobs that run in order.

use crate::config::{Budget, Config, OneOrMany};
use crate::recipe;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use std::collections::HashSet;
use std::path::Path;

/// What can sit beside `jobs` and apply to all of them.
const SHARED: [&str; 11] =
    ["goal", "workers", "escalate", "setup", "format", "commit", "pass_env", "limits", "share", "try_checks", "budget"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub title: Option<String>,
    pub goal: String,
    /// Run once on everything, before a branch is made.
    pub final_checks: Vec<String>,
    /// Covers the whole run.
    pub budget: Option<Budget>,
    pub jobs: Vec<Job>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    /// Empty when the file describes a single job.
    pub name: String,
    /// Stop the run if any of this job's tasks don't get done.
    pub required: bool,
    /// The most this job may spend out of the run's budget.
    pub cap: Option<f64>,
    /// The job with the shared settings filled in.
    pub config: Config,
}

impl Project {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Couldn't read {}. Run `tiermatic init` to create one.", path.display()))?;
        let beside = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, beside).with_context(|| format!("{} isn't valid", path.display()))
    }

    fn parse(text: &str, beside: &Path) -> Result<Self> {
        match serde_yaml_ng::from_str(text)? {
            Value::Mapping(file) if file.contains_key("jobs") => Self::ordered(file, beside),
            file => {
                let config: Config = serde_yaml_ng::from_value(recipe::expand(file, beside)?)?;
                config.validate()?;
                Ok(Self::single(config))
            }
        }
    }

    pub fn single(mut config: Config) -> Self {
        Self {
            title: config.title.take(),
            goal: config.goal.clone(),
            final_checks: std::mem::take(&mut config.final_checks),
            budget: config.budget.clone(),
            jobs: vec![Job { name: String::new(), required: false, cap: None, config }],
        }
    }

    fn ordered(mut file: Mapping, beside: &Path) -> Result<Self> {
        let title =
            file.remove("title").map(serde_yaml_ng::from_value).transpose().context("`title` should be text")?;
        let final_checks =
            file.remove("final").map(serde_yaml_ng::from_value).transpose().context("`final` should be a list")?;
        let Some(Value::Sequence(listed)) = file.remove("jobs") else { bail!("`jobs` should be a list.") };
        ensure!(!listed.is_empty(), "`jobs` needs at least one job.");
        for key in file.keys() {
            let key = key.as_str().unwrap_or("?");
            ensure!(SHARED.contains(&key), "`{key}` can't go beside `jobs`. Put it inside a job.");
        }

        let mut jobs: Vec<Job> = Vec::new();
        for (at, job) in listed.into_iter().enumerate() {
            let Value::Mapping(mut job) = job else { bail!("Job {} should be a list of settings.", at + 1) };
            let name = job.remove("name").and_then(|name| name.as_str().map(|name| name.trim().to_string()));
            let name = name.filter(|name| !name.is_empty() && !name.chars().any(char::is_control));
            let name = name.with_context(|| format!("Job {} needs a `name`.", at + 1))?;
            ensure!(jobs.iter().all(|other| other.name != name), "Two jobs are called `{name}`.");
            jobs.push(one_job(name.clone(), job, &file, beside).with_context(|| format!("in the job `{name}`"))?);
        }

        if let Some(shared) = file.get("workers").and_then(Value::as_mapping) {
            let used: HashSet<&String> = jobs.iter().flat_map(|job| job.config.workers.keys()).collect();
            for name in shared.keys().filter_map(Value::as_str) {
                ensure!(used.contains(&name.to_string()), "No job's `escalate` names the worker `{name}`.");
            }
        }
        let budget = file.get("budget").cloned().map(serde_yaml_ng::from_value).transpose()?;
        ensure!(
            budget.is_some() || jobs.iter().all(|job| job.config.budget.is_none()),
            "Add a `budget` beside `jobs` to cover the whole run."
        );
        let goal = file.get("goal").and_then(Value::as_str).unwrap_or_default().to_string();
        Ok(Self { title, goal, final_checks: final_checks.unwrap_or_default(), budget, jobs })
    }

    pub fn is_ordered(&self) -> bool {
        self.jobs.iter().any(|job| !job.name.is_empty())
    }

    /// Sets the budget for the whole run, or removes every limit.
    pub fn set_budget(&mut self, total: Option<f64>, none: bool) -> Result<()> {
        if none {
            self.budget = None;
            for job in &mut self.jobs {
                (job.cap, job.config.budget) = (None, None);
            }
        } else if let Some(total) = total {
            let limit = self.budget.as_mut().context("Add a `budget` with `per_task` to tiermatic.yml first.")?;
            limit.total = total;
            limit.per_task = limit.per_task.min(total);
            for job in &mut self.jobs {
                if let Some(limit) = &mut job.config.budget {
                    limit.total = job.cap.unwrap_or(total).min(total);
                    limit.per_task = limit.per_task.min(limit.total);
                }
            }
        }
        ensure!(self.budget.is_some() || none, "Add a `budget` to tiermatic.yml, or pass --no-budget.");
        self.jobs.iter().try_for_each(|job| job.config.validate())
    }
}

fn one_job(name: String, mut job: Mapping, shared: &Mapping, beside: &Path) -> Result<Job> {
    let required = job.remove("required").map(serde_yaml_ng::from_value).transpose();
    let required = required.context("`required` should be true or false")?.unwrap_or(false);
    ensure!(!job.contains_key("title"), "`title` is for the whole run. Put it beside `jobs`.");

    let own_budget = match job.remove("budget") {
        None => Mapping::new(),
        Some(Value::Mapping(budget)) => budget,
        Some(_) => bail!("`budget` should have `total`, `per_task` or both."),
    };
    let cap =
        own_budget.get("total").map(|total| total.as_f64().context("`budget.total` should be a number")).transpose()?;
    let own_workers = job.contains_key("workers");
    for (key, value) in shared {
        if key.as_str() != Some("budget") && !job.contains_key(key) {
            job.insert(key.clone(), value.clone());
        }
    }
    let mut budget = shared.get("budget").and_then(Value::as_mapping).cloned().unwrap_or_default();
    budget.extend(own_budget);
    if !budget.is_empty() {
        let mut budget: Budget = serde_yaml_ng::from_value(Value::Mapping(budget))?;
        budget.per_task = budget.per_task.min(budget.total);
        job.insert("budget".into(), serde_yaml_ng::to_value(budget)?);
    }
    // A job that names fewer workers leaves the shared ones it doesn't want out, which isn't a mistake.
    if !own_workers && let Some(escalate) = job.get("escalate").cloned() {
        let tiers: Vec<OneOrMany> = serde_yaml_ng::from_value(escalate).context("`escalate` should be a list")?;
        let wanted: HashSet<String> = tiers.iter().flat_map(OneOrMany::to_vec).collect();
        if let Some(Value::Mapping(workers)) = job.get_mut("workers") {
            workers.retain(|name, _| name.as_str().is_some_and(|name| wanted.contains(name)));
        }
    }

    let config: Config = serde_yaml_ng::from_value(recipe::expand(Value::Mapping(job), beside)?)?;
    config.validate()?;
    Ok(Job { name, required, cap, config })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "
goal: Tidy
workers: { cheap: { agent: claude, model: haiku }, senior: { agent: claude } }
escalate: [cheap, senior]
setup: [shared]
budget: { total: 10, per_task: 0.5 }
final: [everything]
jobs:
  - name: lint
    required: true
    use: lint-fixes
    with: { files: 'src/*', lint: 'lint {item}', test: suite }
    budget: { total: 3 }
  - name: tests
    escalate: [cheap]
    setup: [own]
    tasks: { for_each: 'src/*', prompt: Test }
    accept: [{ run: check }]
";

    fn load(text: &str) -> Result<Project> {
        Project::parse(text, Path::new("."))
    }

    #[test]
    fn jobs_share_settings_and_can_replace_them() {
        let project = load(FILE).unwrap();
        let [lint, tests] = &project.jobs[..] else { panic!() };
        assert_eq!((project.budget.unwrap().total, &project.final_checks[..]), (10.0, &["everything".to_string()][..]));
        assert_eq!((lint.required, lint.cap, lint.config.budget.as_ref().unwrap().per_task), (true, Some(3.0), 0.5));
        assert_eq!(
            (&lint.config.setup[..], &lint.config.final_checks[..]),
            (&["shared".to_string()][..], &["suite".to_string()][..])
        );
        assert_eq!((tests.required, tests.cap, tests.config.workers.len()), (false, None, 1));
        assert_eq!((&tests.config.setup[..], tests.config.goal.as_str()), (&["own".to_string()][..], "Tidy"));
    }

    #[test]
    fn explains_mistakes_and_names_the_job() {
        let error = |from: &str, to: &str| format!("{:#}", load(&FILE.replace(from, to)).unwrap_err());
        assert!(error("name: tests", "name: lint").contains("Two jobs are called"));
        assert!(error("  - name: tests\n    escalate", "  - escalate").contains("needs a `name`"));
        assert!(error("final: [everything]", "accept: []").contains("can't go beside `jobs`"));
        assert!(error("accept: [{ run: check }]", "accept: []").contains("in the job `tests`"));
        assert!(
            error("senior: { agent: claude }", "senior: { agent: claude }, idle: { agent: claude }").contains("`idle`")
        );
        assert!(error("budget: { total: 10, per_task: 0.5 }\n", "").contains("per_task"));
    }

    #[test]
    fn a_file_without_jobs_is_one_job() {
        let text = "workers: { a: { agent: claude } }\nescalate: [a]\ntasks: { for_each: x, prompt: y }\naccept: [{ run: z }]\nfinal: [f]";
        let project = load(text).unwrap();
        assert!(!project.is_ordered() && project.jobs.len() == 1 && project.final_checks == ["f"]);
    }
}
