//! What people read: the plan, task list, worker comparison and logs.

use crate::plan::Piece;
use crate::process;
use crate::project::Project;
use crate::recipe::{self, Recipe};
use crate::store::{Run, Stage, Store, Task};
use anyhow::{Result, ensure};
use std::path::Path;

fn table(rows: &[Vec<String>]) {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<_> = (0..columns)
        .map(|c| rows.iter().filter_map(|r| r.get(c)).map(|v| v.chars().count()).max().unwrap_or(0))
        .collect();
    for row in rows {
        let line: Vec<_> = row.iter().zip(&widths).map(|(value, width)| format!("{value:<width$}")).collect();
        println!("{}", line.join("  ").trim_end());
    }
}

fn row<const N: usize>(values: [&str; N]) -> Vec<String> {
    values.map(String::from).to_vec()
}

pub fn plan(project: &Project, tasks: &[Vec<Piece>]) {
    let ordered = project.is_ordered();
    for (at, (job, pieces)) in project.jobs.iter().zip(tasks).enumerate() {
        let config = &job.config;
        if ordered {
            let required = if job.required { ", and the run stops here if any fail" } else { "" };
            println!("== {}. {}{required}", at + 1, job.name);
        }
        // Later jobs start from what earlier ones change, so their list can only be worked out when they get there.
        println!("Tasks: {}{}", pieces.len(), if at > 0 { " now, which may change by the time it starts" } else { "" });
        for piece in pieces.iter().take(20) {
            println!("  {}", piece.item);
        }
        if pieces.len() > 20 {
            println!("  and {} more", pieces.len() - 20);
        }
        println!();
        let mut rows = vec![row(["TIER", "WORKER", "COUNT", "AGENT", "MODEL"])];
        for (tier, names) in config.escalate.iter().enumerate() {
            for name in names.to_vec() {
                let worker = &config.workers[&name];
                let model = worker.model.as_deref().unwrap_or("default");
                rows.push(row([&(tier + 1).to_string(), &name, &worker.count.to_string(), &worker.label(), model]));
            }
        }
        table(&rows);
        println!("\nAccepted when:");
        for check in config.checks() {
            println!("  {check}");
        }
        for command in config.format_commands() {
            println!("Tidied first with `{command}`");
        }
        if let Some(skip_if) = &config.tasks.skip_if {
            println!("Skipped when `{skip_if}` already passes");
        }
        if ordered && !config.final_checks.is_empty() {
            println!("After this job and every later one: `{}`", config.final_checks.join("`, `"));
        }
        let workers: usize = config.workers.values().map(|worker| worker.count).sum();
        if let Some(budget) = &config.budget {
            if let Some(cap) = job.cap {
                println!("Can spend up to ${cap:.2}");
            }
            // Each attempt sets its whole task budget aside, so a small total can leave workers idle.
            let at_once = (budget.total / budget.per_task + 1e-9) as usize;
            if at_once < workers.min(pieces.len()) {
                println!(
                    "Only {at_once} of the {workers} workers can run at once, because each sets aside ${:.2}.",
                    budget.per_task
                );
            }
        }
        println!();
    }
    if !project.final_checks.is_empty() && ordered {
        println!("Before a branch is made: `{}`", project.final_checks.join("`, `"));
    }
    match &project.budget {
        Some(budget) => {
            println!("Budget: ${:.2} in total, ${:.2} for each task", budget.total, budget.per_task);
            let share = |(job, pieces): (&crate::project::Job, &Vec<Piece>)| {
                let most = job.config.budget.as_ref().map_or(0.0, |budget| budget.per_task) * pieces.len() as f64;
                job.cap.unwrap_or(most).min(most)
            };
            let needed: f64 = project.jobs.iter().zip(tasks).map(share).sum();
            if needed > budget.total {
                println!("If every task used its full share it would cost ${needed:.2}, so some might not get done.");
            }
            if ordered && project.jobs.len() > 1 && project.jobs.iter().all(|job| job.cap.is_none()) {
                println!(
                    "Note: no job has its own `budget`, so the first ones could use it all and leave none for the rest."
                );
            }
        }
        None => println!("Budget: none"),
    }
}

/// The run's tasks under the job each belongs to.
fn by_job(store: &Store, run: &Run) -> Result<Vec<(Stage, Vec<Task>)>> {
    let mut tasks = store.tasks(run.id)?;
    let split = |stage: Stage| {
        let here = tasks.extract_if(.., |task| task.stage == stage.id).collect();
        (stage, here)
    };
    Ok(store.stages(run.id)?.into_iter().map(split).collect())
}

pub fn tasks(store: &Store, run: &Run, active: bool) -> Result<()> {
    let tasks = store.tasks(run.id)?;
    let budgeted = run.project.budget.is_some();
    let count = |state: &str| tasks.iter().filter(|t| t.state == state).count();
    let status = if run.status == "running" && !active { "stopped unexpectedly" } else { &run.status };
    println!(
        "Run {} · {status} · {} accepted, {} skipped, {} failed, {} running, {} queued{}{}{}",
        run.id,
        count("accepted"),
        count("skipped"),
        count("failed"),
        count("running"),
        count("queued"),
        if count("checking") > 0 { format!(", {} to check", count("checking")) } else { String::new() },
        if count("deferred") > 0 { format!(", {} left for later", count("deferred")) } else { String::new() },
        // Without a budget nothing is charged, and "$0.00" would read as free.
        if budgeted {
            // Running tasks are charged their whole allowance until they finish, which isn't money spent.
            let total: f64 = tasks.iter().map(|t| t.spent).sum();
            let held: f64 = tasks.iter().map(|t| t.held).sum();
            let set_aside = if held > 0.0 { format!(", ${held:.2} set aside") } else { String::new() };
            format!(" · ${:.2} charged{set_aside}", total - held)
        } else {
            String::new()
        }
    );
    if let Some(branch) = &run.branch {
        println!("Merged on {branch}");
    }
    if let Some(branch) = &run.failed_branch {
        println!("Work that failed a `final` check is on {branch}");
    }
    for (stage, tasks) in by_job(store, run)? {
        println!();
        if !stage.job.name.is_empty() {
            let status = match (stage.status.as_str(), tasks.is_empty()) {
                ("waiting", _) => "not started",
                ("done", true) => "nothing to do",
                ("broken", _) => "failed a `final` check",
                (status, _) => status,
            };
            println!("== {} · {status}", stage.job.name);
            if tasks.is_empty() {
                continue;
            }
        }
        task_table(&tasks, budgeted);
    }
    Ok(())
}

fn task_table(tasks: &[Task], budgeted: bool) {
    let mut rows = vec![row(["TASK", "STATE", "WORKER", "ATTEMPTS", "CHARGED"])];
    for task in tasks {
        rows.push(row([
            &task.item,
            &task.state,
            task.worker.as_deref().unwrap_or("-"),
            &task.attempts.to_string(),
            &if budgeted { format!("${:.3}", task.spent - task.held) } else { "-".into() },
        ]));
    }
    table(&rows);
}

pub fn workers(store: &Store, run: &Run) -> Result<()> {
    let totals = store.totals(run.id)?;
    let mut rows = vec![row(["WORKER", "MODEL", "ATTEMPTS", "ACCEPTED", "COST", "COST PER ACCEPTED", "AVERAGE TIME"])];
    for total in &totals {
        let model = run
            .project
            .jobs
            .iter()
            .find_map(|job| job.config.workers.get(&total.worker))
            .and_then(|w| w.model.clone())
            .unwrap_or("default".into());
        let nothing_known = total.unknown_costs == total.attempts;
        let each = match total.accepted {
            0 => "-".into(),
            accepted => dollars(total.known_cost / accepted as f64, total.unknown_costs, nothing_known),
        };
        rows.push(row([
            &total.worker,
            &model,
            &total.attempts.to_string(),
            &total.accepted.to_string(),
            &dollars(total.known_cost, total.unknown_costs, nothing_known),
            &each,
            &format!("{:.0}s", total.seconds / total.attempts.max(1) as f64),
        ]));
    }
    table(&rows);

    let accepted: i64 = totals.iter().map(|t| t.accepted).sum();
    let cost: f64 = totals.iter().map(|t| t.known_cost).sum();
    let unknown: i64 = totals.iter().map(|t| t.unknown_costs).sum();
    let nothing_known = unknown == totals.iter().map(|t| t.attempts).sum::<i64>();
    let tasks = store.tasks(run.id)?;
    let skipped = tasks.iter().filter(|t| t.state == "skipped").count();
    let all = tasks.len() - skipped;
    if run.project.is_ordered() {
        let mut rows = vec![row(["JOB", "ACCEPTED", "FAILED", "NO WORK NEEDED", "LEFT", "CHARGED"])];
        for (stage, tasks) in by_job(store, run)? {
            let count =
                |states: &[&str]| tasks.iter().filter(|t| states.contains(&t.state.as_str())).count().to_string();
            rows.push(row([
                &stage.job.name,
                &count(&["accepted"]),
                &count(&["failed"]),
                &count(&["skipped"]),
                &if stage.status == "waiting" {
                    "not started".into()
                } else {
                    count(&["queued", "running", "checking", "deferred"])
                },
                &format!("${:.3}", tasks.iter().map(|t| t.spent - t.held).sum::<f64>() + 0.0),
            ]));
        }
        println!();
        table(&rows);
    }
    if skipped > 0 {
        println!("\nNeeded no work: {skipped}");
    }
    print!("\n{accepted} of {all} tasks accepted. Cost: {}", dollars(cost, unknown, nothing_known));
    if accepted > 0 && !nothing_known {
        print!(", or {} each", dollars(cost / accepted as f64, unknown, false));
    }
    println!();
    Ok(())
}

/// A cost missing from some attempts makes a total a minimum, not an answer.
fn dollars(amount: f64, unknown: i64, nothing_known: bool) -> String {
    let amount = amount + 0.0; // Adding up nothing gives minus zero.
    match (nothing_known, unknown) {
        (true, 1..) => "unknown".into(),
        (_, 0) => format!("${amount:.3}"),
        _ => format!("at least ${amount:.3}"),
    }
}

pub fn logs(store: &Store, run: &Run, item: &str) -> Result<()> {
    let mut found = false;
    for (stage, tasks) in by_job(store, run)? {
        let Some(task) = tasks.iter().find(|t| t.item == item) else { continue };
        found = true;
        if !stage.job.name.is_empty() {
            println!("## {}\n", stage.job.name);
        }
        for (id, worker, outcome) in store.attempts(task.id)? {
            let dir = store.attempt_dir(run.id, id);
            println!("== {worker}: {outcome}\n   {}", dir.display());
            for name in ["setup.log", "skip.log", "before.log", "agent.err", "check.log"] {
                let text = process::tail(&dir.join(name), 4000);
                if !text.is_empty() {
                    println!("-- {name}\n{text}");
                }
            }
            println!();
        }
        if let Some(feedback) = &task.feedback {
            println!("Last turned down because: {feedback}");
        }
    }
    ensure!(found, "Run {} has no task `{item}`. See `tiermatic ps`.", run.id);
    Ok(())
}

pub struct Noticed {
    pub job: String,
    pub item: String,
    pub worker: String,
    pub note: String,
}

/// The last note left on each task, apart from those that say there's nothing to say.
pub fn noticed(store: &Store, run: &Run) -> Result<Vec<Noticed>> {
    let mut found = Vec::new();
    for (job, task) in by_job(store, run)?
        .into_iter()
        .flat_map(|(stage, tasks)| tasks.into_iter().map(move |t| (stage.job.name.clone(), t)))
    {
        for (id, worker, _) in store.attempts(task.id)?.into_iter().rev() {
            let note = process::tail(&store.attempt_dir(run.id, id).join("note.md"), 4000);
            if !note.is_empty() {
                if !note.trim_matches(|c: char| !c.is_alphanumeric()).eq_ignore_ascii_case("none") {
                    found.push(Noticed { job, item: task.item, worker, note });
                }
                break;
            }
        }
    }
    Ok(found)
}

pub fn notes(store: &Store, run: &Run) -> Result<()> {
    let found = noticed(store, run)?;
    if found.is_empty() {
        println!("No notes.");
    }
    let mut heading = String::new();
    for Noticed { job, item, worker, note } in found {
        if job != heading {
            println!("## {job}\n");
            heading = job;
        }
        // Notes come from a model, so keep them from moving the cursor or changing the terminal.
        let note: String = note.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
        println!("== {item} ({worker})\n{note}\n");
    }
    Ok(())
}

pub fn recipes() -> Result<()> {
    for (name, _) in recipe::BUILT_IN {
        let recipe = Recipe::load(name, Path::new("."))?;
        println!("{name}\n  {}", recipe.description);
        let mut rows = Vec::new();
        for param in &recipe.params {
            let default = match &param.default {
                None => "needed".into(),
                Some(value) => match value.as_str() {
                    Some(text) => text.to_string(),
                    None if value.is_sequence() => "optional".into(),
                    None => serde_yaml_ng::to_string(value)?.trim().to_string(),
                },
            };
            rows.push(row([&format!("    {}", param.name), &default, &param.help]));
        }
        table(&rows);
        println!();
    }
    println!("Start with one: tiermatic init <recipe>");
    Ok(())
}
