//! The durable record of runs, tasks and attempts, in `.tiermatic/state.db`.

use crate::config::Config;
use crate::plan::Piece;
use crate::project::{Job, Project};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// Added to the name of a job that holds another's failures.
const RETRY: &str = " (retry)";

pub struct Store {
    db: Mutex<Connection>,
    pub dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Run {
    pub id: i64,
    pub base: String,
    pub project: Project,
    pub status: String,
    pub branch: Option<String>,
    /// Holds work that failed a job's `final` check.
    pub failed_branch: Option<String>,
    /// Started by `wake`, which also makes its branch.
    pub by_wake: bool,
    /// Whether its branches have been seen to be merged. Later changes could make that hard to tell again.
    pub merged: bool,
}

/// One job within a run. It starts from a saved commit and ends at one, which the next job starts from.
#[derive(Debug, Clone)]
pub struct Stage {
    pub id: i64,
    pub job: Job,
    /// waiting, working, done or broken (a `final` check failed)
    pub status: String,
    /// The commit it starts from. Set when it opens.
    pub input: Option<String>,
    /// `input` with the work accepted so far. The next job's input once this one is done.
    pub line: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: i64,
    pub stage: i64,
    pub item: String,
    pub prompt: String,
    /// queued, running, checking, accepted, skipped, failed or deferred
    pub state: String,
    pub tier: usize,
    pub tries: usize,
    pub errors: usize,
    /// Why the last attempt was turned down. Passed to the next worker.
    pub feedback: Option<String>,
    pub accepted_by: Option<String>,
    /// Includes `held`.
    pub spent: f64,
    /// Set aside for an attempt that's still running.
    pub held: f64,
    pub attempts: usize,
    pub worker: Option<String>,
    /// Where its work was committed, on top of what was accepted before it.
    pub commit: Option<String>,
    /// Spending from before a person asked to retry it, which no longer counts against `per_task`.
    pub forgiven: f64,
}

/// An attempt whose agent has finished, so carrying on with it costs nothing.
#[derive(Debug, Clone)]
pub struct Made {
    pub id: i64,
    pub worker: String,
    pub base: String,
    pub passed: bool,
    pub charged: f64,
    pub finished: Finished,
}

#[derive(Debug, Clone, Default)]
pub struct WorkerTotals {
    pub worker: String,
    pub attempts: i64,
    pub accepted: i64,
    pub known_cost: f64,
    pub unknown_costs: i64,
    pub seconds: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Finished {
    pub outcome: &'static str,
    pub cost: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

const RUNS: &str = "
CREATE TABLE runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT, base TEXT NOT NULL, config TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'running', branch TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE attempts (
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id),
  worker TEXT NOT NULL, outcome TEXT NOT NULL DEFAULT 'running',
  cost REAL, charged REAL NOT NULL, input_tokens INTEGER, output_tokens INTEGER,
  started_at REAL NOT NULL DEFAULT (unixepoch('subsec')), finished_at REAL);
CREATE INDEX attempts_task ON attempts(task_id);
";

/// Added when a run could first hold several jobs. The same item can be a task in more than one of them.
const STAGES: &str = "
ALTER TABLE runs ADD COLUMN failed_branch TEXT;
ALTER TABLE runs ADD COLUMN by_wake INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN merged INTEGER NOT NULL DEFAULT 0;
ALTER TABLE attempts ADD COLUMN base TEXT;
CREATE TABLE stages (
  id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER NOT NULL REFERENCES runs(id), job TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'waiting', input TEXT, line TEXT);
CREATE TABLE new_tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT, stage_id INTEGER NOT NULL REFERENCES stages(id),
  item TEXT NOT NULL, prompt TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued',
  tier INTEGER NOT NULL DEFAULT 0, tries INTEGER NOT NULL DEFAULT 0, errors INTEGER NOT NULL DEFAULT 0,
  feedback TEXT, accepted_by TEXT, commit_id TEXT, forgiven REAL NOT NULL DEFAULT 0, UNIQUE (stage_id, item));
CREATE TABLE settled (fingerprint TEXT PRIMARY KEY, outcome TEXT NOT NULL);
";

const TASKS: &str = "
SELECT t.id, t.item, t.prompt, t.state, t.tier, t.tries, t.errors, t.feedback, t.accepted_by,
  COALESCE((SELECT SUM(charged) FROM attempts a WHERE a.task_id = t.id), 0),
  (SELECT COUNT(*) FROM attempts a WHERE a.task_id = t.id),
  (SELECT worker FROM attempts a WHERE a.task_id = t.id ORDER BY a.id DESC LIMIT 1),
  COALESCE((SELECT SUM(charged) FROM attempts a WHERE a.task_id = t.id AND a.outcome = 'running'), 0),
  t.stage_id, t.commit_id, t.forgiven
FROM tasks t JOIN stages s ON s.id = t.stage_id WHERE s.run_id = ?1 ORDER BY t.stage_id, t.id";

fn task(row: &Row) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get(0)?,
        item: row.get(1)?,
        prompt: row.get(2)?,
        state: row.get(3)?,
        tier: row.get::<_, i64>(4)? as usize,
        tries: row.get::<_, i64>(5)? as usize,
        errors: row.get::<_, i64>(6)? as usize,
        feedback: row.get(7)?,
        accepted_by: row.get(8)?,
        spent: row.get(9)?,
        attempts: row.get::<_, i64>(10)? as usize,
        worker: row.get(11)?,
        held: row.get(12)?,
        stage: row.get(13)?,
        commit: row.get(14)?,
        forgiven: row.get(15)?,
    })
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        let dir = root.join(".tiermatic");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".gitignore"), "*\n")?;
        let mut db = Connection::open(dir.join("state.db")).context("Couldn't open .tiermatic/state.db")?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        migrate(&mut db).context("Couldn't update .tiermatic/state.db")?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Self { db: Mutex::new(db), dir })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn create_run(&self, base: &str, project: &Project, by_wake: bool) -> Result<Run> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO runs (base, config, by_wake) VALUES (?1, ?2, ?3)",
            params![base, serde_json::to_string(project)?, by_wake],
        )?;
        let id = tx.last_insert_rowid();
        for job in &project.jobs {
            tx.execute("INSERT INTO stages (run_id, job) VALUES (?1, ?2)", params![id, serde_json::to_string(job)?])?;
        }
        tx.commit()?;
        drop(db);
        self.run(Some(id))
    }

    /// The run with this ID, or the latest one.
    pub fn run(&self, id: Option<i64>) -> Result<Run> {
        self.db()
            .query_row(
                "SELECT id, base, config, status, branch, failed_branch, by_wake, merged FROM runs WHERE ?1 IS NULL OR id = ?1
                 ORDER BY id DESC LIMIT 1",
                [id],
                |row| {
                    Ok(Run {
                        id: row.get(0)?,
                        base: row.get(1)?,
                        project: read_project(&row.get::<_, String>(2)?).map_err(unreadable)?,
                        status: row.get(3)?,
                        branch: row.get(4)?,
                        failed_branch: row.get(5)?,
                        by_wake: row.get(6)?,
                        merged: row.get(7)?,
                    })
                },
            )
            .optional()?
            .context(match id {
                Some(id) => format!("There's no run {id}."),
                None => "There are no runs yet. Start one with `tiermatic up`.".into(),
            })
    }

    /// The run's jobs, in order.
    pub fn stages(&self, run: i64) -> Result<Vec<Stage>> {
        let db = self.db();
        let mut query = db.prepare("SELECT id, job, status, input, line FROM stages WHERE run_id = ?1 ORDER BY id")?;
        let rows = query.query_map([run], |row| {
            Ok((row.get(0)?, row.get::<_, String>(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })?;
        rows.map(|row| {
            let (id, job, status, input, line) = row?;
            Ok(Stage { id, job: serde_json::from_str(&job)?, status, input, line })
        })
        .collect()
    }

    /// Saves where a job starts and what there is to do, together.
    pub fn open_stage(&self, stage: i64, input: &str, pieces: &[Piece]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("UPDATE stages SET status = 'working', input = ?2, line = ?2 WHERE id = ?1", params![stage, input])?;
        for piece in pieces {
            tx.execute(
                "INSERT INTO tasks (stage_id, item, prompt) VALUES (?1, ?2, ?3)",
                params![stage, piece.item, piece.prompt],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_stage_status(&self, stage: i64, status: &str) -> Result<()> {
        self.db().execute("UPDATE stages SET status = ?2 WHERE id = ?1", params![stage, status])?;
        Ok(())
    }

    /// Records accepted work and where it was committed, together. Until this happens the work isn't in the run.
    pub fn land(&self, task: &Task, attempt: i64, worker: &str, commit: &str, fingerprints: &[String]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("UPDATE stages SET line = ?2 WHERE id = ?1", params![task.stage, commit])?;
        tx.execute(
            "UPDATE tasks SET state = 'accepted', accepted_by = ?2, commit_id = ?3, feedback = NULL WHERE id = ?1",
            params![task.id, worker, commit],
        )?;
        tx.execute("UPDATE attempts SET outcome = 'accepted' WHERE id = ?1", [attempt])?;
        settle(&tx, fingerprints, "accepted")?;
        tx.commit()?;
        Ok(())
    }

    /// Remembers how work with these fingerprints turned out: accepted, failed or skipped.
    pub fn settle(&self, fingerprints: &[String], outcome: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        settle(&tx, fingerprints, outcome)?;
        Ok(tx.commit()?)
    }

    pub fn settled(&self) -> Result<HashMap<String, String>> {
        let db = self.db();
        let mut query = db.prepare("SELECT fingerprint, outcome FROM settled")?;
        Ok(query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?)
    }

    pub fn set_merged(&self, run: i64) -> Result<()> {
        self.db().execute("UPDATE runs SET merged = 1 WHERE id = ?1", [run])?;
        Ok(())
    }

    /// Every run, oldest first. Leaves out any whose settings this version can't read.
    pub fn runs(&self) -> Result<Vec<Run>> {
        let ids: Vec<i64> = {
            let db = self.db();
            let mut query = db.prepare("SELECT id FROM runs ORDER BY id")?;
            query.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?
        };
        Ok(ids.into_iter().filter_map(|id| self.run(Some(id)).ok()).collect())
    }

    /// Sorts out what was in progress when a run stopped. Work whose agent had finished goes on to its checks, and the
    /// rest goes back in the queue.
    pub fn reopen(&self, run: &Run) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mine = "task_id IN (SELECT t.id FROM tasks t JOIN stages s ON s.id = t.stage_id WHERE s.run_id = ?1)";
        let stop =
            "UPDATE attempts SET outcome = 'cancelled', finished_at = unixepoch('subsec') WHERE outcome = 'running'";
        tx.execute(&format!("{stop} AND {mine}"), [run.id])?;
        // Runs from before there was a merge queue have accepted work that isn't on a line yet.
        let loose = "SELECT id FROM tasks WHERE state = 'accepted' AND commit_id IS NULL";
        tx.execute(
            &format!(
                "UPDATE attempts SET outcome = 'passed' WHERE outcome = 'accepted' AND {mine} AND task_id IN ({loose})"
            ),
            [run.id],
        )?;
        tx.execute(
            "UPDATE tasks SET state = CASE WHEN (SELECT outcome FROM attempts a WHERE a.task_id = tasks.id
                 ORDER BY a.id DESC LIMIT 1) IN ('checking', 'passed') THEN 'checking' ELSE 'queued' END
             WHERE (state = 'running' OR (state = 'accepted' AND commit_id IS NULL))
               AND stage_id IN (SELECT id FROM stages WHERE run_id = ?1)",
            [run.id],
        )?;
        // Its `final` checks get another go, in case something outside the work was at fault. That costs nothing.
        tx.execute("UPDATE stages SET status = 'working' WHERE status = 'broken' AND run_id = ?1", [run.id])?;
        tx.execute(
            "UPDATE runs SET status = 'running', config = ?2 WHERE id = ?1",
            params![run.id, serde_json::to_string(&run.project)?],
        )?;
        // Any branch `wake` made won't have what's accepted from here on, so it needs to make another.
        tx.execute("UPDATE runs SET branch = NULL, merged = 0 WHERE by_wake AND id = ?1", [run.id])?;
        tx.commit()?;
        Ok(())
    }

    /// Puts failed and deferred tasks back in the queue, with a fresh allowance each. Failed ones start at the top
    /// tier. If later jobs have already built on theirs, they go in a job of their own at the end.
    pub fn retry(&self, run: i64) -> Result<()> {
        let (stages, tasks) = (self.stages(run)?, self.tasks(run)?);
        let mut db = self.db();
        let tx = db.transaction()?;
        for stage in stages {
            let here = || tasks.iter().filter(|t| t.stage == stage.id);
            let again: Vec<_> = here().filter(|t| matches!(t.state.as_str(), "failed" | "deferred")).collect();
            if again.is_empty() {
                continue;
            }
            let mut job = stage.job;
            let mut place = stage.id;
            if stage.status == "done" {
                if !job.name.is_empty() && !job.name.ends_with(RETRY) {
                    job.name += RETRY;
                }
                (job.required, job.cap) = (false, None);
                tx.execute(
                    "INSERT INTO stages (run_id, job, status) VALUES (?1, ?2, 'working')",
                    params![run, serde_json::to_string(&job)?],
                )?;
                place = tx.last_insert_rowid();
            } else if let (Some(cap), Some(budget)) = (&mut job.cap, &job.config.budget) {
                let spent: f64 = here().map(|t| t.spent).sum();
                *cap = cap.max(spent + again.len() as f64 * budget.per_task);
                tx.execute("UPDATE stages SET job = ?2 WHERE id = ?1", params![place, serde_json::to_string(&job)?])?;
            }
            for task in again {
                let tier = if task.state == "failed" { job.config.escalate.len() - 1 } else { task.tier };
                tx.execute(
                    "UPDATE tasks SET stage_id = ?2, state = 'queued', tier = ?3, tries = 0, forgiven = ?4 WHERE id = ?1",
                    params![task.id, place, tier as i64, task.spent],
                )?;
            }
        }
        Ok(tx.commit()?)
    }

    /// Gives a job that already has its tasks a commit to start from.
    pub fn start_stage(&self, stage: i64, input: &str) -> Result<()> {
        self.db().execute("UPDATE stages SET input = ?2, line = ?2 WHERE id = ?1", params![stage, input])?;
        Ok(())
    }

    pub fn set_status(&self, run: i64, status: &str) -> Result<()> {
        self.db().execute("UPDATE runs SET status = ?2 WHERE id = ?1", params![run, status])?;
        Ok(())
    }

    pub fn set_failed_branch(&self, run: i64, branch: Option<&str>) -> Result<()> {
        self.db().execute("UPDATE runs SET failed_branch = ?2 WHERE id = ?1", params![run, branch])?;
        Ok(())
    }

    pub fn set_branch(&self, run: i64, branch: &str) -> Result<()> {
        self.db().execute("UPDATE runs SET branch = ?2 WHERE id = ?1", params![run, branch])?;
        Ok(())
    }

    /// Every task in the run, job by job.
    pub fn tasks(&self, run: i64) -> Result<Vec<Task>> {
        let db = self.db();
        let mut query = db.prepare(TASKS)?;
        Ok(query.query_map([run], task)?.collect::<Result<_, _>>()?)
    }

    pub fn save_task(&self, task: &Task) -> Result<()> {
        self.db().execute(
            "UPDATE tasks SET state = ?2, tier = ?3, tries = ?4, errors = ?5, feedback = ?6, accepted_by = ?7
             WHERE id = ?1",
            params![
                task.id,
                task.state,
                task.tier as i64,
                task.tries as i64,
                task.errors as i64,
                task.feedback,
                task.accepted_by
            ],
        )?;
        Ok(())
    }

    /// Records the attempt at its full allowance, so a crash can't make spending disappear.
    pub fn start_attempt(&self, task: i64, worker: &str, allowance: f64, base: &str) -> Result<i64> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("UPDATE tasks SET state = 'running' WHERE id = ?1", [task])?;
        tx.execute(
            "INSERT INTO attempts (task_id, worker, charged, base) VALUES (?1, ?2, ?3, ?4)",
            params![task, worker, allowance, base],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Also called as soon as the agent has finished, so that its work and what it cost are safe before the checks.
    pub fn finish_attempt(&self, id: i64, finished: &Finished, charged: f64) -> Result<()> {
        self.db().execute(
            "UPDATE attempts SET outcome = ?2, cost = ?3, charged = ?4, input_tokens = ?5, output_tokens = ?6,
             finished_at = COALESCE(finished_at, unixepoch('subsec')) WHERE id = ?1",
            params![
                id,
                finished.outcome,
                finished.cost,
                charged,
                finished.input_tokens as i64,
                finished.output_tokens as i64
            ],
        )?;
        Ok(())
    }

    pub fn attempts(&self, task: i64) -> Result<Vec<(i64, String, String)>> {
        let db = self.db();
        let mut query = db.prepare("SELECT id, worker, outcome FROM attempts WHERE task_id = ?1 ORDER BY id")?;
        let rows = query.query_map([task], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The task's last attempt, if its agent finished and its checks didn't.
    pub fn made(&self, task: i64) -> Result<Option<Made>> {
        let row = |row: &Row| {
            let outcome: String = row.get(2)?;
            let finished = Finished {
                outcome: "checking",
                cost: row.get(4)?,
                input_tokens: row.get::<_, Option<i64>>(6)?.unwrap_or(0) as u64,
                output_tokens: row.get::<_, Option<i64>>(7)?.unwrap_or(0) as u64,
            };
            let (passed, waiting) = (outcome == "passed", outcome == "checking");
            let made = Made {
                id: row.get(0)?,
                worker: row.get(1)?,
                base: row.get(3)?,
                passed,
                charged: row.get(5)?,
                finished,
            };
            Ok((passed || waiting).then_some(made))
        };
        let sql = "SELECT id, worker, outcome, COALESCE(base, ''), cost, charged, input_tokens, output_tokens
                   FROM attempts WHERE task_id = ?1 ORDER BY id DESC LIMIT 1";
        Ok(self.db().query_row(sql, [task], row).optional()?.flatten())
    }

    pub fn totals(&self, run: i64) -> Result<Vec<WorkerTotals>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT a.worker, COUNT(*), SUM(a.outcome = 'accepted'), COALESCE(SUM(a.cost), 0),
               SUM(a.cost IS NULL AND a.outcome <> 'running'),
               COALESCE(SUM(a.finished_at - a.started_at), 0)
             FROM attempts a JOIN tasks t ON t.id = a.task_id JOIN stages s ON s.id = t.stage_id WHERE s.run_id = ?1 AND a.outcome <> 'skipped'
             GROUP BY a.worker ORDER BY MIN(a.id)",
        )?;
        let rows = query.query_map([run], |row| {
            Ok(WorkerTotals {
                worker: row.get(0)?,
                attempts: row.get(1)?,
                accepted: row.get(2)?,
                known_cost: row.get(3)?,
                unknown_costs: row.get(4)?,
                seconds: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Prompts, logs and the patch for one attempt.
    pub fn attempt_dir(&self, run: i64, attempt: i64) -> PathBuf {
        self.dir.join("runs").join(run.to_string()).join(attempt.to_string())
    }

    /// The accepted attempt's number and the worker behind it.
    pub fn accepted_attempt(&self, task: &Task) -> Result<(i64, String)> {
        let attempts = self.attempts(task.id)?;
        let (id, worker, _) =
            attempts.iter().rev().find(|a| a.2 == "accepted").context("An accepted task has no accepted attempt")?;
        Ok((*id, worker.clone()))
    }
}

/// Runs from before there were jobs hold a single job's settings.
fn read_project(text: &str) -> Result<Project> {
    match serde_json::from_str(text) {
        Ok(project) => Ok(project),
        Err(_) => Ok(Project::single(serde_json::from_str::<Config>(text)?)),
    }
}

fn unreadable(error: anyhow::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, error.into())
}

fn settle(tx: &Transaction, fingerprints: &[String], outcome: &str) -> Result<()> {
    for fingerprint in fingerprints {
        tx.execute("INSERT OR REPLACE INTO settled (fingerprint, outcome) VALUES (?1, ?2)", [fingerprint, outcome])?;
    }
    Ok(())
}

/// Brings `.tiermatic/state.db` up to date without losing earlier runs.
fn migrate(db: &mut Connection) -> Result<()> {
    // The tasks table is rebuilt, and its rows are only linked up again at the end.
    db.pragma_update(None, "foreign_keys", "OFF")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > 1 {
        bail!("It was made by a newer version of Tiermatic.");
    }
    if version == 0 {
        let count = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'tasks'";
        let has_runs = tx.query_row(count, [], |row| row.get::<_, i64>(0))? > 0;
        if !has_runs {
            tx.execute_batch(RUNS)?;
        }
        tx.execute_batch(STAGES)?;
        if has_runs {
            let runs: Vec<(i64, String, String)> = {
                let mut query = tx.prepare("SELECT id, base, config FROM runs ORDER BY id")?;
                let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                rows.collect::<Result<_, _>>()?
            };
            for (run, base, config) in runs {
                let job = match read_project(&config) {
                    Ok(project) => serde_json::to_string(&project.jobs[0])?,
                    Err(_) => config,
                };
                // Its accepted work hasn't been combined yet. `merge` and `--resume` see to that.
                tx.execute(
                    "INSERT INTO stages (run_id, job, status, input, line) VALUES (?1, ?2, 'working', ?3, ?3)",
                    params![run, job, base],
                )?;
                tx.execute(
                    "INSERT INTO new_tasks (id, stage_id, item, prompt, state, tier, tries, errors, feedback, accepted_by)
                     SELECT id, ?2, item, prompt, state, tier, tries, errors, feedback, accepted_by
                     FROM tasks WHERE run_id = ?1",
                    params![run, tx.last_insert_rowid()],
                )?;
                tx.execute(
                    "UPDATE attempts SET base = ?2 WHERE task_id IN (SELECT id FROM tasks WHERE run_id = ?1)",
                    params![run, base],
                )?;
            }
            tx.execute_batch("DROP TABLE tasks")?;
        }
        tx.execute_batch("ALTER TABLE new_tasks RENAME TO tasks; PRAGMA user_version = 1;")?;
    }
    Ok(tx.commit()?)
}
