//! `tiermatic.yml`: parsing and validation.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Context given to every worker.
    #[serde(default)]
    pub goal: String,
    pub workers: BTreeMap<String, Worker>,
    pub tasks: Tasks,
    /// Let workers pass on what they learn: tips, and why work was turned down.
    #[serde(default)]
    pub share: bool,
    /// Let Claude workers run the commands in `accept` on their own copy before they hand it in.
    #[serde(default)]
    pub try_checks: bool,
    /// Commands run in every fresh checkout, such as `npm ci`.
    #[serde(default)]
    pub setup: Vec<String>,
    /// Tidies the files a worker changed before they're checked, such as `npx prettier --write {changed}`.
    pub format: Option<OneOrMany>,
    /// The commit message for each task. Just the item if left out.
    pub commit: Option<String>,
    /// The pull request's title. The goal if left out.
    pub title: Option<String>,
    /// Environment variables that setup and checks may see, besides the basics such as PATH.
    #[serde(default)]
    pub pass_env: Vec<String>,
    pub accept: Vec<Rule>,
    /// Who tries first, and who gets the work when they fail.
    pub escalate: Vec<Tier>,
    pub budget: Option<Budget>,
    #[serde(default)]
    pub limits: Limits,
    /// Commands the combined work must pass, for this job and every one after it. In a file without jobs, before `merge`
    /// creates a branch.
    #[serde(default, rename = "final")]
    pub final_checks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    pub agent: AgentKind,
    pub model: Option<String>,
    #[serde(default = "one")]
    pub count: usize,
    /// The program to run when `agent: command`.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extra arguments for the agent's own CLI.
    #[serde(default)]
    pub args: Vec<String>,
    /// Let a Claude worker run shell commands. The other agents follow their own settings.
    #[serde(default)]
    pub shell: bool,
    /// Dollars per million tokens, for agents that report tokens but no cost.
    pub price: Option<Price>,
    /// A flat dollar cost, for agents that report nothing.
    pub cost_per_attempt: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    Opencode,
    Command,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    /// Cached input. Charged at the full input price when left out.
    pub cached: Option<f64>,
    pub output: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tasks {
    /// One task for each tracked file or folder matching this pattern.
    pub for_each: Option<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub prompt: Option<String>,
    /// A command that passes when a task needs no work. It's then skipped without spending anything.
    pub skip_if: Option<String>,
    /// Tasks written out by hand, instead of or as well as `for_each`.
    #[serde(default)]
    pub list: Vec<ListedTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListedTask {
    pub item: String,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub run: Option<String>,
    pub only_changes: Option<OneOrMany>,
    /// Text the change can't add more of, such as `eslint-disable`.
    pub no_new: Option<OneOrMany>,
    pub catches_bugs: Option<CatchesBugs>,
}

/// Tests have to fail when the code they test is deliberately broken.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatchesBugs {
    /// The file to break.
    #[serde(rename = "in")]
    pub file: String,
    /// Runs the tests.
    pub run: String,
    /// The percentage of breaks they must notice.
    #[serde(default = "most")]
    pub at_least: u8,
}

fn most() -> u8 {
    70
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            Self::One(value) => vec![value.clone()],
            Self::Many(values) => values.clone(),
        }
    }
}

/// One rung of the ladder: a worker, or several that share the work.
pub type Tier = OneOrMany;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub total: f64,
    /// The most one task may use across all its attempts. Also what each attempt sets aside while it runs.
    pub per_task: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub attempt_timeout: String,
    pub check_timeout: String,
    /// Tries a task gets on each tier before it moves up.
    pub tries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { attempt_timeout: "15m".into(), check_timeout: "10m".into(), tries: 1 }
    }
}

fn one() -> usize {
    1
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.workers.is_empty(), "Add at least one worker.");
        for (name, worker) in &self.workers {
            worker.validate(name, self.budget.is_some())?;
        }

        ensure!(!self.escalate.is_empty(), "`escalate` needs at least one worker.");
        let mut seen = HashSet::new();
        for tier in &self.escalate {
            let names = tier.to_vec();
            ensure!(!names.is_empty(), "`escalate` has an empty tier.");
            for name in names {
                ensure!(self.workers.contains_key(&name), "`escalate` names `{name}`, which isn't in `workers`.");
                ensure!(seen.insert(name.clone()), "`{name}` is in `escalate` twice.");
            }
        }
        for name in self.workers.keys() {
            ensure!(seen.contains(name), "Worker `{name}` isn't in `escalate`, so it would never get work.");
        }

        ensure!(self.tasks.for_each.is_some() || !self.tasks.list.is_empty(), "`tasks` needs `for_each` or `list`.");
        ensure!(self.tasks.for_each.is_none() || self.tasks.prompt.is_some(), "`tasks.for_each` needs a `prompt`.");

        ensure!(
            !self.accept.is_empty(),
            "`accept` needs at least one rule. Unchecked work is the problem this solves."
        );
        ensure!(
            !self.try_checks || !self.commands_to_try().is_empty(),
            "`try_checks` needs a `run` or `catches_bugs` rule, so there's something to try."
        );
        for rule in &self.accept {
            let kinds =
                [rule.run.is_some(), rule.only_changes.is_some(), rule.no_new.is_some(), rule.catches_bugs.is_some()];
            ensure!(
                kinds.into_iter().filter(|set| *set).count() == 1,
                "Each `accept` rule is one of `run`, `only_changes`, `no_new` or `catches_bugs`."
            );
            if let Some(bugs) = &rule.catches_bugs {
                ensure!((1..=100).contains(&bugs.at_least), "`catches_bugs.at_least` is a percentage from 1 to 100.");
            }
        }

        for command in self.format_commands() {
            ensure!(command.contains("{changed}"), "`format` needs `{{changed}}`, which stands for the files to tidy.");
        }
        if let Some(budget) = &self.budget {
            ensure!(budget.total.is_finite() && budget.total > 0.0, "`budget.total` must be more than 0.");
            ensure!(budget.per_task >= 0.01, "`budget.per_task` must be at least 0.01.");
            ensure!(budget.per_task <= budget.total, "`budget.per_task` is more than `budget.total`.");
        }
        ensure!(self.limits.tries > 0, "`limits.tries` must be at least 1.");
        self.attempt_timeout()?;
        self.check_timeout()?;
        Ok(())
    }

    pub fn attempt_timeout(&self) -> Result<Duration> {
        parse_duration(&self.limits.attempt_timeout)
    }

    pub fn check_timeout(&self) -> Result<Duration> {
        parse_duration(&self.limits.check_timeout)
    }

    pub fn format_commands(&self) -> Vec<String> {
        self.format.as_ref().map(OneOrMany::to_vec).unwrap_or_default()
    }

    pub fn allowed_paths(&self) -> Option<Vec<String>> {
        let paths: Vec<_> =
            self.accept.iter().filter_map(|rule| rule.only_changes.as_ref()).flat_map(OneOrMany::to_vec).collect();
        (!paths.is_empty()).then_some(paths)
    }

    /// The commands a worker can run for itself. Planting bugs is left to the real check.
    pub fn commands_to_try(&self) -> Vec<String> {
        let mut commands: Vec<String> = Vec::new();
        for rule in &self.accept {
            let command = rule.run.as_ref().or(rule.catches_bugs.as_ref().map(|bugs| &bugs.run));
            commands.extend(command.filter(|command| !commands.contains(command)).cloned());
        }
        commands
    }

    /// Each check in words, for the plan and the workers.
    pub fn checks(&self) -> Vec<String> {
        let describe = |rule: &Rule| match rule {
            Rule { run: Some(run), .. } => format!("`{run}` passes"),
            Rule { only_changes: Some(paths), .. } => format!("only `{}` is changed", paths.to_vec().join("`, `")),
            Rule { no_new: Some(texts), .. } => format!("none of these are added: `{}`", texts.to_vec().join("`, `")),
            Rule { catches_bugs: Some(bugs), .. } => format!(
                "`{}` passes, and fails for at least {}% of the small bugs and of the tougher bugs put in `{}`, one at a time",
                bugs.run, bugs.at_least, bugs.file
            ),
            _ => String::new(),
        };
        self.accept.iter().map(describe).collect()
    }
}

impl Worker {
    fn validate(&self, name: &str, has_budget: bool) -> Result<()> {
        ensure!(self.count > 0, "Worker `{name}` has a count of 0.");
        ensure!(
            (self.agent == AgentKind::Command) != self.command.is_empty(),
            "Worker `{name}`: use `command` with `agent: command`, and only then."
        );
        ensure!(!self.shell || self.agent == AgentKind::Claude, "Worker `{name}`: `shell` is only for Claude workers.");
        let prices = [
            self.cost_per_attempt,
            self.price.as_ref().map(|p| p.input),
            self.price.as_ref().and_then(|p| p.cached),
            self.price.as_ref().map(|p| p.output),
        ];
        ensure!(
            prices.into_iter().flatten().all(|p| p.is_finite() && p >= 0.0),
            "Worker `{name}` has a negative price."
        );
        if has_budget && self.cost_per_attempt.is_none() {
            match self.agent {
                AgentKind::Codex if self.price.is_none() => bail!(
                    "Codex reports tokens, not cost. Give `{name}` a `price` or `cost_per_attempt` so the budget works."
                ),
                AgentKind::Command => bail!("Give `{name}` a `cost_per_attempt` so the budget works."),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn label(&self) -> String {
        match self.agent {
            AgentKind::Claude => "claude".into(),
            AgentKind::Codex => "codex".into(),
            AgentKind::Opencode => "opencode".into(),
            AgentKind::Command => self.command.join(" ").chars().take(40).collect(),
        }
    }
}

pub fn parse_duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let scale = match unit.trim() {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => bail!("`{text}` isn't a duration. Use something like 90s, 15m or 1h."),
    };
    let seconds = number.parse::<u64>().ok().and_then(|n| n.checked_mul(scale)).filter(|n| (1..=604_800).contains(n));
    Ok(Duration::from_secs(seconds.with_context(|| format!("`{text}` isn't a duration between 1s and 7 days."))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "
workers:
  cheap: { agent: opencode, model: a/b, count: 2 }
  senior: { agent: claude }
tasks: { for_each: 'src/*', prompt: 'Fix {item}' }
accept: [{ run: 'true' }]
escalate: [cheap, senior]
";

    fn check(text: &str) -> Result<()> {
        serde_yaml_ng::from_str::<Config>(text)?.validate()
    }

    #[test]
    fn accepts_a_ladder_and_shared_tiers() {
        check(BASE).unwrap();
        check(&BASE.replace("[cheap, senior]", "[[cheap, senior]]")).unwrap();
    }

    #[test]
    fn rejects_mistakes_that_would_waste_money() {
        assert!(check(&BASE.replace("[cheap, senior]", "[cheap]")).is_err(), "idle worker");
        assert!(check(&BASE.replace("[cheap, senior]", "[cheap, boss]")).is_err(), "unknown worker");
        assert!(check(&BASE.replace("accept: [{ run: 'true' }]", "accept: []")).is_err(), "no checks");
        check(&format!("{BASE}try_checks: true")).unwrap();
        let nothing = BASE.replace("[{ run: 'true' }]", "[{ only_changes: a }]");
        assert!(check(&format!("{nothing}try_checks: true")).is_err(), "nothing to try");
        assert!(check(&format!("{BASE}bugdet: {{ total: 5 }}")).is_err(), "typo");
        assert!(check(&format!("{BASE}budget: {{ total: 0, per_task: 0 }}")).is_err(), "zero budget");
        let codex = BASE.replace("agent: claude", "agent: codex");
        check(&codex).unwrap();
        assert!(check(&format!("{codex}budget: {{ total: 5, per_task: 1 }}")).is_err(), "codex without a price");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        for bad in ["", "15", "0s", "m", "-1s", "9999999999999999999h"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }
}
