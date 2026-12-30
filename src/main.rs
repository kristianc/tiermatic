mod agent;
mod bugs;
mod check;
mod clock;
mod config;
mod fingerprint;
mod git;
mod item;
mod merge;
mod plan;
mod pr;
mod process;
mod project;
mod recipe;
mod report;
mod scheduler;
mod stages;
mod store;
mod tougher;
mod tryout;
mod wake;
mod yaml;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use git::Repo;
use project::Project;
use stages::Journey;
use std::fs::{File, TryLockError};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use store::Store;

const EXAMPLE: &str = include_str!("../examples/tiermatic.yml");

/// Give work to a mix of coding agents and keep only what passes your checks.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// The file that describes the work
    #[arg(short, long, global = true, default_value = "tiermatic.yml")]
    file: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create an example tiermatic.yml, from a recipe if you name one
    Init { recipe: Option<String> },
    /// List the ready-made recipes and their settings
    Recipes,
    /// Show the tasks, workers and most it can spend, without running anything
    Plan,
    /// Run the work
    Up {
        /// Carry on with a run that stopped. Uses the settings it started with.
        #[arg(long)]
        resume: bool,
        /// Which run to resume. The latest if left out.
        #[arg(long, requires = "resume")]
        run: Option<i64>,
        /// Also have another go at tasks that failed, starting with the best workers, and at any left over when a job
        /// reached its budget
        #[arg(long, requires = "resume")]
        retry_failed: bool,
        /// Change the total budget, in dollars
        #[arg(long)]
        budget: Option<f64>,
        /// Run without a spending limit
        #[arg(long, conflicts_with = "budget")]
        no_budget: bool,
        /// Keep each attempt's working copy, for debugging
        #[arg(long)]
        keep: bool,
    },
    /// Check for work and do it, now or at set times
    ///
    /// With no time it checks once, does any work and exits. With --at or --every it keeps running, and sleeps in
    /// between. It puts accepted work on a branch, then waits for you to merge or delete that before doing more.
    Wake {
        /// When to wake each day, on the 24-hour clock, such as 02:00. Use commas for several.
        #[arg(long, value_name = "TIME", value_delimiter = ',')]
        at: Vec<clock::TimeOfDay>,
        /// Check now and then this often, such as 30m or 2h
        #[arg(long, value_name = "TIME", conflicts_with = "at", value_parser = gap)]
        every: Option<Duration>,
    },
    /// Show each task and who has it
    Ps { run: Option<i64> },
    /// Show what a task's attempts did and why they were turned down
    Logs {
        item: String,
        #[arg(long)]
        run: Option<i64>,
    },
    /// Show what workers noticed, such as likely bugs they were told not to fix
    Notes { run: Option<i64> },
    /// Compare workers by cost per accepted task
    Report { run: Option<i64> },
    /// Combine accepted work on a new branch
    Merge {
        run: Option<i64>,
        /// Defaults to tiermatic/<run>
        #[arg(long)]
        branch: Option<String>,
    },
    /// Push the accepted work and open a draft pull request on GitHub
    Pr {
        run: Option<i64>,
        /// The branch to merge into. The repository's default if left out.
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, default_value = "origin")]
        remote: String,
        /// Open it ready for review instead of as a draft
        #[arg(long)]
        ready: bool,
        /// Show the title and description without pushing or opening anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the current run, and any `wake` that's waiting, and remove the working copies
    Down,
    /// Passes a worker's request to try its checks on to the run
    #[command(hide = true)]
    Relay { socket: PathBuf },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    if let Action::Relay { socket } = &cli.command {
        tryout::relay(socket)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Action::Recipes = cli.command {
        report::recipes()?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Action::Init { recipe } = &cli.command {
        let example = match recipe.as_deref() {
            None => EXAMPLE,
            Some("unit-tests") => include_str!("../examples/unit-tests.yml"),
            Some("jobs") => include_str!("../examples/jobs.yml"),
            Some("lint-fixes") => include_str!("../examples/lint-fixes.yml"),
            Some(other) => bail!("There's no recipe called `{other}`. See `tiermatic recipes`."),
        };
        let mut file =
            File::create_new(&cli.file).with_context(|| format!("Couldn't create {}", cli.file.display()))?;
        file.write_all(example.as_bytes())?;
        println!("Created {}. Edit it, then run `tiermatic plan`.", cli.file.display());
        return Ok(ExitCode::SUCCESS);
    }

    let repo = Repo::find(&std::env::current_dir()?)?;
    if let Action::Plan = cli.command {
        let project = Project::load(&cli.file)?;
        report::plan(&project, &tasks_now(&repo, &project)?);
        warn(&repo, &project)?;
        return Ok(ExitCode::SUCCESS);
    }

    let store = Store::open(&repo.root)?;
    match cli.command {
        Action::Init { .. } | Action::Recipes | Action::Plan | Action::Relay { .. } => unreachable!("handled above"),
        Action::Up { resume, run, retry_failed, budget, no_budget, keep } => {
            let _lock = lock(&store)?;
            let mut run = if resume {
                let run = store.run(run)?;
                can_resume(&store, &run, retry_failed)?;
                run
            } else {
                let mut project = Project::load(&cli.file)?;
                project.set_budget(budget, no_budget)?;
                check_programs(&project)?;
                tasks_now(&repo, &project)?;
                warn(&repo, &project)?;
                store.create_run(&repo.head()?, &project, false)?
            };
            if resume {
                run.project.set_budget(budget, no_budget)?;
                check_programs(&run.project)?;
                if retry_failed {
                    say_retry(&store, &run)?;
                }
                store.reopen(&run)?;
                run.by_wake = false; // A person is running it now, so tell them what to do next.
                if retry_failed {
                    store.retry(run.id)?;
                }
            }

            let unfinished = work(&repo, &store, &run, &*cancel_on_signals()?, keep, &|job, commit| {
                stages::all(&repo, job, commit)
            })?;
            Ok(if unfinished == 0 { ExitCode::SUCCESS } else { ExitCode::from(2) })
        }
        Action::Wake { at, every } => {
            let when = match every {
                Some(gap) => wake::When::Every(gap),
                None if at.is_empty() => wake::When::Now,
                None => wake::When::At(at),
            };
            let done = wake::wake(&repo, &store, &cli.file, &when)?;
            Ok(if done { ExitCode::SUCCESS } else { ExitCode::from(2) })
        }
        Action::Ps { run } => {
            if try_lock(&store, "wake.lock")?.is_none() {
                println!("{}\n", std::fs::read_to_string(store.dir.join("wake.next")).unwrap_or("Awake".into()));
                if run.is_none() && store.runs()?.is_empty() {
                    return Ok(ExitCode::SUCCESS);
                }
            }
            let run = store.run(run)?;
            report::tasks(&store, &run, try_lock(&store, "lock")?.is_none())?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Logs { item, run } => {
            report::logs(&store, &store.run(run)?, &item)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Notes { run } => {
            report::notes(&store, &store.run(run)?)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Report { run } => {
            report::workers(&store, &store.run(run)?)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Merge { run, branch } => {
            let _lock = lock(&store)?;
            let run = store.run(run)?;
            let branch = branch.unwrap_or_else(|| format!("tiermatic/{}", run.id));
            let complete = combine(&repo, &store, &run, &branch, &*cancel_on_signals()?)?;
            Ok(if complete { ExitCode::SUCCESS } else { ExitCode::from(2) })
        }
        Action::Pr { run, base, title, remote, ready, dry_run } => {
            let _lock = lock(&store)?;
            let run = store.run(run)?;
            let base = base.map_or_else(|| pr::default_base(&repo), Ok)?;
            ensure!(
                repo.is_on_remote(&run.base, &remote, &base)?,
                "This run started from commits that aren't on {remote}/{base}, so the pull request would include them. \
                 Push them first, run `git fetch {remote}`, or choose another branch with --base."
            );
            let branch = match &run.branch {
                Some(branch) if repo.has_branch(branch)? => {
                    let tip = stages::tip(&run, &store.stages(run.id)?);
                    let old = store.tasks(run.id)?.iter().all(|task| task.commit.is_none());
                    ensure!(
                        old || repo.is_ancestor(&tip, &format!("refs/heads/{branch}"))?,
                        "Run {} has more accepted work than {branch} does. Delete that branch, then run this again.",
                        run.id
                    );
                    branch.clone()
                }
                _ => {
                    let branch = format!("tiermatic/{}", run.id);
                    combine(&repo, &store, &run, &branch, &*cancel_on_signals()?)?;
                    println!();
                    branch
                }
            };
            let title = title.unwrap_or_else(|| pr::title(&run));
            let body = pr::body(
                &run,
                &store.stages(run.id)?,
                &store.tasks(run.id)?,
                &pr::included(&repo, &store, &run, &branch)?,
            );
            if dry_run {
                println!("{branch} → {base}\n\n# {title}\n\n{body}");
                return Ok(ExitCode::SUCCESS);
            }
            repo.push(&remote, &branch)?;
            println!("{}", pr::open(&repo, &branch, &base, &title, &body, ready)?);
            Ok(ExitCode::SUCCESS)
        }
        Action::Down => {
            stop(&store, "wake.lock", "wake.pid")?;
            stop(&store, "lock", "pid")?;
            let workspaces = workspaces(&repo)?;
            if workspaces.exists() {
                std::fs::remove_dir_all(&workspaces)?;
            }
            println!("Stopped. Results and logs are kept in .tiermatic/");
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Says what to do instead when carrying on would do nothing.
fn can_resume(store: &Store, run: &store::Run, retry: bool) -> Result<()> {
    let tasks = store.tasks(run.id)?;
    let again = |state: &str| matches!(state, "failed" | "deferred");
    let left = tasks.iter().filter(|t| again(&t.state)).count();
    if retry {
        ensure!(left > 0, "Run {} has no failed tasks to retry.", run.id);
        return Ok(());
    }
    let stages = store.stages(run.id)?;
    let Some(stage) = stages.iter().find(|stage| stage.status != "done") else {
        ensure!(
            left == 0,
            "Run {} has finished, and {left} of its tasks didn't get done. Try those again with `tiermatic up --resume --retry-failed`.",
            run.id
        );
        bail!("Run {} is already complete.", run.id);
    };
    let here: Vec<_> = tasks.iter().filter(|t| t.stage == stage.id).collect();
    let stuck = stage.job.required
        && here.iter().any(|t| again(&t.state))
        && here.iter().all(|t| again(&t.state) || matches!(t.state.as_str(), "accepted" | "skipped"));
    ensure!(
        !stuck,
        "{} is required, and has nothing left but tasks that didn't get done. Try those again with \
         `tiermatic up --resume --retry-failed`.",
        stage.job.name
    );
    Ok(())
}

/// Says what a retry could cost before any of it is spent.
fn say_retry(store: &Store, run: &store::Run) -> Result<()> {
    let tasks = store.tasks(run.id)?;
    let (mut count, mut most, mut best) = (0, 0.0, Vec::new());
    for stage in store.stages(run.id)? {
        let config = &stage.job.config;
        let here = tasks.iter().filter(|t| t.stage == stage.id);
        let again: Vec<_> = here.filter(|t| matches!(t.state.as_str(), "failed" | "deferred")).collect();
        count += again.len();
        most += again.len() as f64 * config.budget.as_ref().map_or(0.0, |budget| budget.per_task);
        if again.iter().any(|t| t.state == "failed") {
            best.extend(config.escalate.last().map(config::OneOrMany::to_vec).unwrap_or_default());
        }
    }
    best.sort();
    best.dedup();
    let with = if best.is_empty() { String::new() } else { format!(", the failed ones with {}", best.join(" and ")) };
    print!("Trying {count} of the tasks again{with}. ");
    match &run.project.budget {
        None => println!("There's no spending limit."),
        Some(budget) => {
            let left = budget.total - tasks.iter().map(|t| t.spent).sum::<f64>();
            if left < 0.01 {
                println!();
                bail!(
                    "The run has used its ${:.2} budget. Allow more with --budget, such as --budget {:.2}.",
                    budget.total,
                    budget.total + most
                );
            }
            println!("This can cost up to ${:.2} more.", most.min(left));
        }
    }
    Ok(())
}

fn gap(text: &str) -> Result<Duration, String> {
    config::parse_duration(text).map_err(|error| error.to_string())
}

/// Does a run's work and reports on it. Returns how many tasks are left, or at least 1 if it stopped early.
fn work(
    repo: &Repo,
    store: &Store,
    run: &store::Run,
    cancel: &AtomicBool,
    keep: bool,
    choose: stages::Choose,
) -> Result<usize> {
    let workspaces = workspaces(repo)?.join(run.id.to_string());
    if run.project.is_ordered() {
        println!("Run {} · jobs: {}", run.id, run.project.jobs.len());
    }
    let result = Journey { repo, store, run, workspaces: &workspaces, cancel, keep }.work(choose);
    if !keep {
        let _ = std::fs::remove_dir_all(&workspaces);
    }
    let stopped = match result {
        Ok(stopped) => stopped,
        Err(error) => {
            store.set_status(run.id, "stopped: an error")?;
            return Err(error);
        }
    };
    store.set_status(run.id, &stopped.as_ref().map_or("finished".into(), |why| format!("stopped: {why}")))?;

    println!();
    report::workers(store, run)?;
    let unfinished = scheduler::unfinished(store, run.id)?;
    if let Some(why) = &stopped {
        let next = if run.by_wake { "" } else { " Carry on with `tiermatic up --resume`." };
        println!("\nNot finished: {why}.{next}");
    }
    let noticed = report::noticed(store, run)?.len();
    if noticed > 0 {
        println!("\nWorkers left notes on {noticed} of the tasks. Read them with `tiermatic notes`.");
    }
    if !run.by_wake && store.tasks(run.id)?.iter().any(|task| task.state == "accepted") {
        println!("\nCombine the accepted work with `tiermatic merge`, or open a pull request with `tiermatic pr`.");
    }
    Ok(unfinished.max(usize::from(stopped.is_some())))
}

/// Returns whether everything accepted made it onto the branch.
fn combine(repo: &Repo, store: &Store, run: &store::Run, branch: &str, cancel: &AtomicBool) -> Result<bool> {
    let workspaces = workspaces(repo)?.join(format!("{}-merge", run.id));
    let result = merge::merge(repo, store, run, &workspaces, branch, cancel);
    let _ = std::fs::remove_dir_all(&workspaces);
    let merged = result?;
    for (item, why) in &merged.left_out {
        println!("✗ {item}  left out: {why}");
    }
    println!("\nBranch {branch} has {} accepted. Your own branch hasn't changed.", merged.included);
    Ok(merged.left_out.is_empty())
}

/// The tasks each job would have if it started from the last commit. Fails if there are none at all.
fn tasks_now(repo: &Repo, project: &Project) -> Result<Vec<Vec<plan::Piece>>> {
    let files = repo.tracked_files(&repo.head()?)?;
    if let [job] = &project.jobs[..] {
        return Ok(vec![plan::expand(&job.config, &files)?]);
    }
    let named =
        |job: &project::Job| plan::pieces(&job.config, &files).with_context(|| format!("in the job `{}`", job.name));
    project.jobs.iter().map(named).collect()
}

fn missing_programs(project: &Project) -> Vec<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found =
        |program: &str| program.contains('/') || std::env::split_paths(&path).any(|d| d.join(program).is_file());
    let mut missing: Vec<_> = project
        .jobs
        .iter()
        .flat_map(|job| job.config.workers.values())
        .map(agent::program)
        .filter(|p| !found(p))
        .map(String::from)
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

fn check_programs(project: &Project) -> Result<()> {
    let missing = missing_programs(project);
    ensure!(missing.is_empty(), "Install {} first, or remove the workers that use it.", missing.join(" and "));
    Ok(())
}

fn warn(repo: &Repo, project: &Project) -> Result<()> {
    if repo.has_uncommitted_changes()? {
        eprintln!("Note: workers start from your last commit, so they won't see your uncommitted changes.");
    }
    for job in project.jobs.iter().filter(|job| job.config.allowed_paths().is_none()) {
        let whose = if job.name.is_empty() { String::new() } else { format!(" in the job `{}`", job.name) };
        eprintln!("Note: without an `only_changes` rule{whose}, a worker could pass by editing the checks themselves.");
    }
    for program in missing_programs(project) {
        eprintln!("Note: `{program}` isn't installed.");
    }
    Ok(())
}

/// Working copies live outside the repository, so tools inside them don't pick up its files by looking upwards.
fn workspaces(repo: &Repo) -> Result<PathBuf> {
    let cache = match std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(cache) => cache,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME isn't set")?).join(".cache"),
    };
    let mut hasher = DefaultHasher::new();
    repo.root.hash(&mut hasher);
    Ok(cache.join("tiermatic").join(format!("{:016x}", hasher.finish())))
}

fn try_lock(store: &Store, name: &str) -> Result<Option<File>> {
    let file = File::options().create(true).truncate(false).read(true).write(true).open(store.dir.join(name))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn lock(store: &Store) -> Result<File> {
    let lock = try_lock(store, "lock")?.context("Tiermatic is already running here. See `tiermatic ps`.")?;
    write_pid(&store.dir.join("pid"))?;
    Ok(lock)
}

fn write_pid(path: &Path) -> Result<()> {
    Ok(std::fs::write(path, std::process::id().to_string())?)
}

/// The lock shows that the process is alive, so an old process ID is never signalled.
fn stop(store: &Store, lock: &str, pid: &str) -> Result<()> {
    if try_lock(store, lock)?.is_some() {
        return Ok(());
    }
    let pid: i32 = std::fs::read_to_string(store.dir.join(pid))?.trim().parse()?;
    // SAFETY: plain syscall with no memory arguments.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let asked = Instant::now();
    while asked.elapsed() < Duration::from_secs(20) {
        if try_lock(store, lock)?.is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("Process {pid} hasn't stopped after 20 seconds.")
}

fn cancel_on_signals() -> Result<Arc<AtomicBool>> {
    let cancel = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
        // `nohup` ignores the hang-up signal so that a program outlives its terminal. Leave that alone.
        if !(signal == signal_hook::consts::SIGHUP && ignored(signal)) {
            signal_hook::flag::register(signal, cancel.clone())?;
        }
    }
    Ok(cancel)
}

fn ignored(signal: i32) -> bool {
    // SAFETY: with no new action, sigaction only writes the current one to `current`.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0 && current.sa_sigaction == libc::SIG_IGN
    }
}

/// Lets the tests stop the program dead at a chosen moment. Does nothing in a release build.
pub fn crash_point(name: &str) {
    if cfg!(debug_assertions) && std::env::var("TIERMATIC_CRASH_AT").is_ok_and(|at| at == name) {
        std::process::abort();
    }
}
